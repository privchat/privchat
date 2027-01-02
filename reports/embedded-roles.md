# Embedded server roles

## Phase 3 delivery status

Regional Raft, independent Logic business handling and File transfer ship
together. The monolith remains supported. Distributed targets require all four roles.
The standalone Logic directory and publication lookup and the File proxy
are partial implementations.

Phase 3 preflight runs `bash scripts/gate-msg-e2e.sh split`
with the frozen release. Two Gates start without static Msg seeds and
serve ten SDK phases through one standalone Msg. One Logic handles
discovery and publication for two File workers. Msg loads
`PRIVCHAT_FILE_OPENER` with two private `file_node` sources and its own
issuer certificate. The audit requires its live issuer lease before
starting a separate test issuer with a distinct identity. Once that
issuer finishes three publication and claim checks and exits, the frozen
SDK `chunked` example authenticates through Gate, requests a new upload
via Msg, checks partial progress, finishes the upload, verifies the
digest via `file/get_url` and checks deduplication. It also probes
`file/request_upload_token` with the uppercase digest before and after
publication. Both token APIs use the same Logic existence check.
With remote grants enabled, loss of the issuer returns a service error
even when the object is available in the local database. During the SDK
upload, the fixture requires four existence queries on the Logic writer
connection. PostgreSQL bind parameter logging is disabled.

After both private owners accept 64 KiB, the standalone fixture kills
file-1, observes lease expiry in PostgreSQL and starts the same identity on
its original volume. It requires a newer ready registration. The issuer
continues with the original tokens, offsets and file IDs, checks duplicate
chunks and completion, and verifies three signed downloads and byte ranges.
It then kills file-2 and waits for its registration to expire before the
SDK opens a fourth upload through Msg. The audit matches the SDK file ID
to a fourth sealed Logic grant on file-1 and its callback hash. Both
registrations must recover before exit. This exercises process loss on one
host. It does not demonstrate recovery after volume loss or immediate
rerouting before lease expiry.

A local run of these File checks against the 67d7f56 binaries passed
all ten SDK phases on the second attempt. The first attempt returned
HTTP 500 in the system sender test before File injection. Its cause
remains open. This run does not count as preflight for newer binaries.
The example maps two reserved `.invalid` URLs to loopback File listeners
only when `PRIVCHAT_TEST_FILE_PORTS` is set. The SDK example checks
metadata. The separate issuer fixture checks encrypted byte downloads
on both File nodes through HTTPS terminators on loopback. The public edge
and its certificate chain still need deployment-specific verification.

In regional mode, ordinary media sends use the same Raft timeline event
as text. Previously the coordinator captured that event from a provisional
message transaction and discarded the transaction after submission. It now
locks each distinct upload in file ID order and checks ownership and binding
before proposing. A handle may be used in competing channels, so these sends
retain exclusive regional ordering and a full projection barrier. Both role
references survive when a single handle serves as original and thumbnail.
Logic rechecks the binding predicate when it applies the message, attachments
and dispatch rows in one PostgreSQL transaction. Standalone sends retain
their synchronous transaction.

The four-group cold restart test sends and downloads an SDK image before
and after restart. It compares both roles in every voter's applied WAL to
the database and counts attempted reference inserts, including rolled-back
ones. Its isolated HTTP listener serves only the fixture storage directory.
This checks the embedded File path separately from independent File upload.

Msg still uses PostgreSQL directly. The following checks remain open.

- [ ] Run multi-Gate, single Msg, single Logic and multiple File processes.
  Exercise login, permissions, business APIs, background jobs, upload,
  resume, publication and download with database access denied to Gate,
  Msg and File.
- [ ] Remove Msg's root package and SQL dependencies. Verify that Logic
  projects committed prefixes and fences the old writer during failover.
- [ ] Run the four services together for 24 hours with regional Raft,
  redundant Logic and PostgreSQL HA. Reconcile messages, cursors and file
  records after failures and verify the backlog drains.
- [ ] Recheck the monolith and both single-region four-service profiles against the same release.

The first extraction used libraries inside the existing processes.

| Owner | Current responsibility |
| --- | --- |
| Core and Internal | Session binding, Gate source codes, Msg route frames and registration proofs, timeline payloads and projection interfaces |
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
and dispatches images through the embedded Logic adapter. The default Msg binary still depends
on that root server via the embedded-server feature. Logic projects membership, approvals and group
profiles. The root server still assembles a profile edit and its timeline
notice in one transaction.
This extraction does not extend which domain writes enter Raft.

## Single-region deployment

The cost-effective target runs multiple Gates, one Msg, one Logic and
multiple File nodes as independent processes. Msg and Logic can share a host.
Logic synchronously commits standalone writes to PostgreSQL before acknowledgment. Msg and Logic
remain single points of failure. Verify separate
startup, business calls, message persistence, upload and download, and
database isolation before advertising this topology.

Run at least two File nodes in separate failure domains per upload region.
Route new sessions to healthy nodes with available bandwidth and access to
the selected storage source. Changing Gates must preserve upload affinity.
Stop one File and verify new uploads avoid it. Local sessions must wait for
their owner or explicitly restart. Only negotiated takeover with the old
writer fenced may resume elsewhere. Verify a single publication and count
restarted uploads separately from successful resumes.

The current two-role compatibility path embeds Logic and File in the
serving Msg process. Standalone keeps all roles in one process.

A three-voter cluster tolerates one lost voter while a five-voter
cluster tolerates two, assuming a connected majority and the required
storage remain available. Adding voters does not add business API replicas.
Only the group-zero coordinator starts the full application after binding
groups, acquiring the PostgreSQL writer lock and passing the recovery barrier.

For regional Raft, start with multiple Gates and three voters on independent failure domains.
Budget projection, foreground work and background tasks independently.
Independent File deployment should follow attachment load. Remote Logic
replicas should follow measured API or task pressure. They must still
fence each projection writer, preserve idempotency and bound total database
connections. Both remote deployments require separate acceptance.

## Standalone Raft library boundary

The default `privchat-msg` binary still assembles the root application. The
library now builds without that assembly. The package keeps its application
dependency optional so existing `cargo build -p privchat-msg` commands keep
producing the binary. To test the kernel alone, run

```sh
cargo test -p privchat-msg --lib --no-default-features
bash scripts/check-server-deps.sh
```

The dependency gate checks the full normal and build graph in that mode.
The package's development dependencies still include SQLx for PostgreSQL
fixtures in the binary tests. Library tests require no database connection.

| Previous owner | Current owner | Callers |
| --- | --- | --- |
| Root regional authority, admission errors and quorum views | Internal authority | Regional adapters and Msg coordinator |
| Region config, partition selection and pressure limits | Msg config | Startup, routing, retention and recovery |
| Region network lanes, wire codec, plan and file access | Msg library modules under region/ | Voter loop, WAL and membership |
| Region WAL and flush statistics | Msg library WAL and metrics | Disk, projection and metrics exporter |
| Region archive implementation and Disk snapshot checks | Msg library archive | Disk and the regional archive adapter |

The archive adapter pins one applied record under the timeline lock, releases
the lock and then reads the file. Recovery validates the exact cluster
identity and snapshot shape before staging the certified chain. Binary
recovery tests compile the same WAL source with private fault hooks. These
hooks are absent from production builds. The coordinator, business image decoder and application runtime still
need the embedded adapter.

The Msg library now implements Raft Storage in `storage.rs`. The previous
`region/disk.rs` injects business image validation through `Inspect`.
Both live apply and cold reconstruction call the same decoder. WAL
ownership, membership, checkpoints, the read floor, and per-channel
positions remain in the library. Readers can pin applied entries but cannot
mutate the live index. Shard tickets and epoch decoding moved to
`log_context.rs`, shared by forwarding, routing and recovery.

The 2,141-byte fixture `crates/privchat-msg/tests/fixtures/5afe47f-wal.bin`
was written by the WAL implementation at commit 5afe47f using synthetic
messages. It contains a coordinator binding and four routed entries. Entries
2 and 3 use epoch 0. Entry 4 starts epoch 2 at PTS 10. Entry 5 is committed
but unapplied. Preserve these bytes when changing the current writer.

## Starting the projection workers

The Msg library checks the complete ordered group set, local voter identity,
bootstrap membership and coordinator term before opening a Logic session.
It verifies each cursor against the applied WAL or a certified archive.
An empty database requires a verifiable initial prefix in every group.
The first slot must fence at the exact coordinator term. Older installations
can have higher per-group terms in the other slots, which remain monotonic.

Logic implements Internal's `ProjectionBootstrap` in one PostgreSQL
transaction. Only after a successful commit does Msg publish the observed
positions and return runnable workers to the supervisor. A failed bind or
an ambiguous commit returns no workers. The next attempt must reconcile
the database under a new coordinator term. This interface runs in process.

## Projection receipts

The Msg library owns applied-prefix reads, archive selection, retry limits,
and the decision to publish a cursor. The embedded application supplies
the business decoder and the Logic projection target. Both use Internal's
typed fence error. The embedded adapter supplies the Logic startup implementation.

A transaction may read the cursor once. An idle cursor or a previously
attempted commit recovered from PostgreSQL can only acknowledge the
observed index. A fresh batch fixes its end index and term before Logic
applies the images. Logic must present that exact pair before COMMIT.
A successful return must match the observed or attempted index before
Msg advances its published cursor. A mismatch fences the worker.

A lost COMMIT response leaves exactly two valid outcomes. The next
transaction must find either the last confirmed pair or the attempted
pair. In the latter case Msg publishes it separately so another group
can make progress before the next batch.

## Partition directory

Logic reads up to 4097 ordered rows from PostgreSQL through the Internal
directory interface. Msg accepts exactly 4096 rows with consecutive IDs
starting at zero, owners in the configured group range and nonnegative
epochs. It validates the entire directory before publishing routes. A
duplicate cannot mask a missing partition even when the count matches.
Only a control entry from the current source group may request a handoff.
Logic still checks ownership and epoch in the projection transaction.

## Ordered identity and channel changes

Logic owns account deltas, device version checks, refresh operations, login
audits, push settings and device registration projections. The existing
repository interfaces still supply the speculative business edits. An embedded
adapter acquires the regional ordering guard before opening the transaction,
keeps it while Logic captures the delta, rolls back the preview and waits for
projected submission. Standalone edits commit directly. A replayed registration
never restores a live connection.

The same boundary covers friendship and block changes, including the assistant
channel binding. Logic captures both directions under the same savepoint and
validates the predecessor before replay. Private channel creation checks the
canonical pair before allocating an ID. Group creation freezes the initial
members, versions and QR key before submission. The adapters still own the
transaction lifetime for these previews. Persisted image types from Logic
are temporarily re-exported through the root crate.

## Group changes and Msg ingress

Membership mutations use the same Logic implementation for rollback-only
planning and replay. Approval checks the moderator and compares the pending
request deadline with the recorded decision timestamp. Replay also checks
the inviter's active role and current invitation policy. A predecessor
mismatch aborts the projection transaction without advancing its cursor.
Standalone and regional writes share the member upsert and interval-close
operations. The root adapter retains the regional ordering guard.

The optional Internal feature `msg-ingress` owns PMR1 frames, verified
channel hints, pre-dispatch refusals and peer proofs. Msg imports these
contracts directly. The root server re-exports them for existing callers
and owns the route wait budget. Gate builds without that feature. The
dependency check includes all Internal features and checks Gate separately.

## Timeline ownership

Msg retains ordering, admission barriers and the choice of the next PTS
relative to the applied prefix. Logic locks the channel and recipient set,
reads the PostgreSQL baseline, checks current sending permissions and
allocates the commit row ID. The root adapter supplies the existing privacy
settings decoder and protocol system-message discriminator.

The V1 event, read cursor and delivery receipt have shared payload definitions
in Internal. Logic replays the frozen event without consulting current sending
permissions. Channel PTS, message head, attachment claims, deduplication,
commit log, outbox, recipient rows and unread counts use the same transaction
as the group checkpoint. A rename notice reuses the same V1 projection.
Read-cursor replay checks the previous cursor and channel head before applying
the captured unread count. Receipt replay checks the direct-channel participants.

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
Full remote business calls, upload scheduling and owner failover remain future work.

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

After moving the timeline SQL into Logic, the same four Debug runs passed
again with 200 messages per deployment and matching voter prefixes of
211 and 7. The workspace library, binary and embedded projection suite
passed 840 tests with 30 ignored. Twelve ignored cases passed separately
against isolated PostgreSQL, including the first delivery receipt, prefix
retry, authorization changes and three-voter recovery. Eleven read-cursor
tests and one atomic group-rename test also passed. The fixed JSON fixtures
check the existing image shape independently of the Rust payload definitions.

After extracting identity, relationship and channel operations, 847 tests
passed with 30 ignored. Twelve of those ignored tests passed separately on
PostgreSQL. A separate direct-channel test covered concurrent creation,
reverse-order retry and replay.

The native load client now drains incoming events and replies to push
requests. Two five-voter runs of 1,000 writes each had disconnected with
the earlier sender. Both reruns passed with matching voter prefixes and
unchanged server deadlines. With the updated sender, 200 writes passed in
each Debug topology (monolith, two Gates with one Msg, three voters and
five voters). The two Raft groups reached matching prefixes [212, 8] on
three voters and [213, 9] on five. In a separate three-voter interruption
test both Gates restarted and registered while their sole seed was down.
These local runs check correctness only. They do not establish capacity
or replace a fresh 24-hour run.

After the group and ingress extraction, 849 tests passed with 30 ignored.
Eight regional tests and two Msg projector tests from the ignored set
passed separately against disposable PostgreSQL. Five dependency guard
tests passed. A local three-voter Debug run through routed ingress moved
partition 3625 from group 1 to 0 and back. Ingress observed epochs 1 and 2.
The stale plan was rejected. Cold restart preserved the mapping, counts,
timestamps and PTS heads, with identical applied prefixes [95, 746].
Startup refused a missing directory. This is a functional test only.

The kernel-only suite passed 24 tests with DATABASE_URL,
PRIVCHAT_TEST_DATABASE_URL and PROTOC unset. The Release-only wire benchmark
was ignored. The workspace library, binary and selected integration suites
passed 854 test executions with 30 ignored. Three WAL tests run in both
library and binary contexts. The two projector fault cases and the
three-voter marker recovery case passed separately on isolated PostgreSQL.
All six dependency guard tests passed. These checks do not certify the
earlier Release build or substitute for live cluster acceptance.

After moving the Storage implementation, 856 test executions passed with
30 ignored, including three WAL tests run in two contexts. The isolated
kernel subset passed 25 tests. The business adapter opened the 5afe47f
fixture unchanged, hid the unapplied entry and preserved its PTS after
apply and a second restart. The kernel also rejected a malformed suffix
without publishing its valid prefix. Three ignored PostgreSQL recovery
cases passed separately. In a local three-voter Debug archive test, cold
restart restored messages, PTS, routes, outbox, cursor versions and unread
counts. All voters agreed through [310, 599]. This does not measure
production capacity or demonstrate a rolling upgrade.

## Projection and routing regression (2026-12-30)

The workspace library, binary and selected regional integration suites
passed 860 tests with 30 ignored. Three of those ignored PostgreSQL tests
passed separately (lost receipt, retired sequence and all three apply
markers behind PostgreSQL). The Msg library without default features or
database URLs passed 32 tests with one ignored.

Two local three-voter, two-group Debug runs agreed through [81, 766]
after routed migration and [122, 827] after PostgreSQL backup restoration
and archive replay. Both retained routing on restart and refused a missing
directory. These are functional checks only. The harness used its release
directory layout with Debug server binaries.

## Startup verification (2026-12-30)

The kernel and the binary recovery fixture must use the same journal
reader for bootstrap and replay. The first test run caught a separate
process-local WAL registry in the fault-injection build. Passing the
journal implementation into bootstrap restored both archive and marker
recovery. The marker test now rejects both a mixed set before opening
the transaction and a consistent foreign set against the stored identity.

After the fix, workspace library, binary and selected integration tests
passed 862 cases with 30 ignored. Three ignored PostgreSQL cases passed
separately. The isolated kernel passed 34 tests with one ignored. Local
Debug runs with two groups and three voters agreed through [420, 470]
after routed migration and [286, 688] after archive restoration. Both
preserved routes on restart and refused a missing directory. This covers
embedded startup only, not remote registration or a production soak.

## Request tracing on the existing message path

Gate generates a new random ID for each business request and one-way
frame, including login, independently of the optional timing collector.
PCFH carries 16 bytes in TLV 0x0A (19 bytes including type and length).
Gate builds the internal header from its own connection record. Client
headers cannot select the ID. A routed Msg preserves the field on retry.
The server rejects malformed, duplicate or all-zero IDs. An older Gate
may omit the field. Msg then starts a local trace. Standalone starts one
at the client boundary.

The dispatch task exposes `context::current_trace_id()` and a debug span
named `msg_dispatch` with `traceId` and `biz_type`. The ID is scoped to
the handler future, including preflight and response handling. The external
event envelope retains its independent legacy identifier. The internal
trace ID travels only in the msgtrans extension header. A detached Tokio task
does not inherit the scope. Durable projection, background jobs and the
planned remote Logic and File calls still require explicit propagation.
No tracing fields are added to client responses, application messages or WAL.

With the isolated Raft test binaries and SDK in place, run both modes.

```sh
PRIVCHAT_BURST_TRACE=1 python3 scripts/gate_msg_e2e.py multi --raft-release --raft-groups 2 --acceptance migrate --routed-ingress
PRIVCHAT_BURST_TRACE=1 python3 scripts/gate_msg_e2e.py multi --raft-release --raft-groups 2 --acceptance migrate --routed-ingress --verify-gate-traces
```

The first checks one distinct nonzero trace per SDK acknowledgment from
the dispatch scope. Only requests carrying the PCFH trace can emit this
diagnostic. The second also joins every observed ID against Gate's
per-request timing records. These diagnostics are opt-in and check
correlation, not production throughput.

On 2026-12-30, two local Debug migration runs used two Gates, three
voters and two Raft groups. With Gate timing disabled, all 400 SDK ACKs
had distinct propagated IDs. With Gate timing enabled, all 400 in the
second run also matched the Gate logs. Each run reconciled 400 durable
message IDs, PTS and dispatch rows. Both passed migration and restart
checks. The workspace library, binaries and selected integrations passed
864 tests with 30 ignored. All 47 Gate script tests passed.

## Single-region directory prototype

The opt-in `directory-link` feature provides a Logic listener and a
shared msgtrans client. No existing binary starts a new listener by
default. Gate and Msg can opt in per process. Both standalone File modes require registration.
Deployments without a directory keep static seeds. Gate delivery leases
remain mandatory in both modes. This directory cannot elect a leader, authorize a projection
or transfer upload ownership.

Migration 013 creates the directory version, registration history and
current slots. Logic serializes changes on the cluster row in PostgreSQL.
Only registration and discovery use these tables. The first registration
starts with no ready capabilities. A renewal advertises a subset of the
operator-approved mask. The lease lasts 30 seconds and the suggested
renewal interval is 10 seconds. A repeated sequence cannot extend its
deadline. Drain immediately removes new routing eligibility and blocks
renewal. Unregister retires the boot. Keep stable node names and new boot
IDs on restart. The prototype supports up to 4096 distinct slot names
per role per cluster, including tombstones. Registration history has no
automatic pruning yet.

After a transport timeout the agent retries the same renewal request,
including its sequence, readiness and trace, on the next replica. The
remaining TTL bounds the next renewal delay. A readiness change during
retry triggers a fresh sequence immediately after the retry succeeds.

If the first registration reply is lost for a full TTL, the exact same
request may receive an expired proof (response code 6, token only).
Logic checks the authenticated peer, endpoint, capabilities, boot and
request ID under the directory lock. Only the current, never renewed,
undrained and unretired slot qualifies. This reply carries no deadline,
does not change the directory and cannot authorize discovery or routing.
The agent uses the proof with a fresh registration ID and the same boot.
A concurrent replacement still fences that request. The new generation
starts unready and requires its own successful renewal.

A full snapshot and its watermark share a SQL statement. A delta returns
the last state of each changed slot since the requested revision, including
deletions. The consumer verifies the whole update before changing its
cache. It checks both its own deadline and candidate deadlines even when
no later revision arrives. Measure TTL from the local monotonic request
start with a 250 ms margin. Discard expired grants. On a gap fetch a new
snapshot. On epoch change discard all old data and register again.
Before calling `rotate_after_restore`, isolate the former cluster and
obtain the exact restored checkpoint. The method is local to Logic and
is never a remote operation.

### Directory transport

Use a dedicated msgtrans TCP listener with mutual TLS. Logic maps the
SHA-256 fingerprint of the verified client leaf DER to a configured
principal. Role, node, endpoint and allowed capabilities come from that
map. Use identical policies on every Logic replica. The bounded handler
uses a 2.5 second operation budget. A timeout can leave an unknown commit
outcome. Reuse the same registration request ID on retry.

The msgtrans extension header consists of the ASCII selector
`PC/directory/1` followed by `0a 00 10` and a nonzero 16-byte trace ID.
The server echoes this header on replies. The pinned msgtrans Rust client
returns only the payload. It retains local trace context and validates
the request ID and expected response kind. The payload starts with a
16-byte request ID and one method or result byte. Integers are big-endian.
Changing trace IDs leaves both payloads identical.

| Request | Code | Successful result |
| --- | --- | --- |
| Version | 1 | Epoch and revision |
| Register | 2 | Lease and remaining TTL |
| Renew | 3 | Lease and remaining TTL |
| Discover | 4 | Snapshot or coalesced delta for an allowed role |
| Drain | 5 | Revision |
| Unregister | 6 | Revision |
| Identity | 7 | Cluster, epoch, revision and peer mapping from the authenticated certificate |

The listener rejects unknown peers and unsupported calls. A missing or
malformed header cannot initiate a database operation. Responses carry
no SQL error strings. Current scope uses explicit discovery requests.
Watch push, capability negotiation, supervised
rollout and production capacity verification remain outstanding.

### Opt-in registration and discovery

Apply migration 013 before starting the directory. Build with
`cargo build --workspace --bins --features privchat-logic/directory-link`.
Run `privchat-logic --directory-only --config-file logic.json` with
`DATABASE_URL` pointing at the same PostgreSQL database for each Logic
replica. This command serves registration only. Business handlers still run
inside the application. Operators supply Logic endpoints as seeds.

```json
{
  "cluster": "example", "bind": "10.0.0.2:9101", "max_inflight": 64,
  "ca": "ca.pem", "certificate": "logic.pem", "key": "logic.key",
  "peers": [
    {"fingerprint":"<gate leaf SHA256 hex>", "role":"gate", "node":"gate-1", "address":"10.0.0.3:9001", "capabilities":1},
    {"fingerprint":"<voter leaf SHA256 hex>", "role":"msg", "node":"1", "address":"10.0.0.4:9201", "capabilities":1}
  ]
}
```

Use the 64 hexadecimal digits of each leaf certificate's DER SHA-256
digest without separators. Give each process a distinct key (0600 on Unix).
Set `PRIVCHAT_DIRECTORY_CLIENT` separately on Gate and Msg to a JSON file
like this Gate example.

```json
{
  "cluster":"example", "node":"gate-1", "seeds":["10.0.0.2:9101"],
  "server_name":"logic.internal", "ca":"ca.pem",
  "certificate":"gate.pem", "key":"gate.key"
}
```

Use a server name covered by every seed's certificate. Omit Gate's static
Msg seeds and discovery directory. Retain the normal Gate secrets and Msg
pins. For each voter use its decimal node ID, Raft cluster name, own leaf
and concrete Msg bind address matching the peer map. Register all voters.
Only the coordinator advertises readiness for direct Gate connections.

Agents renew leases with jitter and rotate through Logic seeds on failure.
Gate polls Msg changes every 1.5–2 seconds. The cached caller and target
leases must both be live. On expiry Gate withdraws affected links and
cannot fall back to advertised or saved addresses. Msg checks its own
lease on registration, heartbeat and session open. A restored directory
with a rotated epoch requires restarting agents. Lease renewal and
discovery stay off the message path.

Run against a dedicated disposable PostgreSQL database. The ignored
integration tests use the production migration runner and generate local
test certificates. The process test uses a temporary directory for keys.

```sh
cargo test -p privchat-internal --features directory-link --lib
PRIVCHAT_TEST_DIRECTORY_URL="$TEST_DB" cargo test -p privchat-logic \
  --features directory-link --test directory -- --ignored --test-threads=1
```

Local verification on 2026-12-30 used the README-pinned msgtrans source
533505f and PostgreSQL. The workspace library, binaries and selected
integrations passed 879 tests including the 11 migration tests, with 30
ignored. Three opt-in directory tests passed separately. One used two
connection pools for competing registrations, expiry, replay, withdrawal
and epoch rotation. The second used a real loopback msgtrans mTLS listener,
three client certificates and a PostgreSQL-backed directory. It checked
certificate allowlisting, cross-role renewal refusal, registration replay,
discovery and withdrawal. The third used two Logic processes and a
TCP relay. It held back the registration reply until the committed lease
was expired in PostgreSQL. Recovery used one boot ID, two request IDs
and two generations. It then dropped a committed readiness reply and
checked the heartbeat sequence, revision and expiration across replica
failover. Finally it stopped both replicas for 31 seconds and verified
expiry, re-registration and rejection of the prior generation.

For the SDK migration fixture, build the Logic binary alongside the server
in the same profile and run
`python3 scripts/gate_msg_e2e.py multi --raft-release --raft-groups 2 --acceptance migrate --directory`.
The local run used debug server binaries in the fixture's release layout.
Two Gates had empty Msg seed lists. The test checked 400 durable IDs,
PTS and dispatch rows, migrated a partition in both directions and killed
all three voters. Both Gates rediscovered the serving coordinator after
restart. The two applied prefixes agreed across voters before and after
restart. These checks cover local correctness only. Release throughput,
cross-host failover and a 24-hour run of this build remain unverified.

## Local File process for existing proxy uploads

The opt-in File binary serves `PUT /api/app/files/chunk?offset=N` and
`GET /api/app/files/status` for existing `proxy_offset_v1` manifests.
The embedded server still issues tokens and handles completion, legacy abort,
whole uploads, downloads and S3. Route just these two proxy operations
to the new process on the same host for legacy sessions. Keep S3 status on the embedded
handler. The two processes must see the **same node-local volume** and
honor its session locks. Keep each session on its original owner.

Build with `cargo build -p privchat-file -p privchat-logic --bins --features privchat-logic/directory-link`.
Provide a separate client configuration using the certificate format above.
In the Logic peer list set `role` to `file`, `node` to the client node,
`address` to the exact loopback listener and `capabilities` to 2.
This bit permits reporting resume availability only. New upload placement
must not select this endpoint. File needs neither database credentials nor
the site attachment keys. Use an HTTPS reverse proxy for external access.

Example file.json for a storage root at /srv/privchat/storage

```json
{
  "bind":"127.0.0.1:9880",
  "session_root":"/srv/privchat/storage/tmp/uploads",
  "max_inflight":8
}
```

```sh
PRIVCHAT_DIRECTORY_CLIENT=/etc/privchat/file-client.json \
  privchat-file --resume-only --config-file file.json
```

The existing chunked subdirectory must pass a create, write, sync and
remove probe at startup and every ten seconds. A failed probe withdraws
readiness. An unavailable volume returns a retryable HTTP 503. The
listener also needs a live Logic lease. HTTP admission limits concurrent
requests before buffering chunks of at most 8 MiB each. Use the same
`X-Upload-Token` and `X-Chunk-SHA256` headers as the embedded server.
To roll back, drain the listener and return both routes to the embedded
process on that volume. Neither deployment changes upload ownership.

Run the process test after applying migrations to disposable databases
and building the two binaries above. Keep the test databases isolated
from other upload tests because the fixture cleans unused objects.

```sh
PRIVCHAT_TEST_BIN_DIR="$PWD/target/debug" \
PRIVCHAT_TEST_DATABASE_URL="$TEST_DB" PRIVCHAT_TEST_DIRECTORY_URL="$DIRECTORY_DB" \
cargo test --test resumable_upload_e2e_test -- file_listener:: --ignored --test-threads=1
```

Local verification on 2026-12-30 passed 35 File library tests, nine
resumable upload cases, seven multipart cases and nine S3 wiring cases.
The process case launched File with a cleared environment and just its
client configuration. It checked refusal before registration, wrong-secret
handling, volume outage and recovery, digest failure, part replay and
late writes after publication. The embedded server published one database
row and the stored bytes matched the encrypted test attachment exactly.
The multipart crash helper ran only through its parent cases.

## Creating proxy sessions on a registered File worker

This optional step moves manifest creation for new local proxy sessions
to File. Embedded Logic still authenticates the user, checks attachment
policy, negotiates transport, reserves the file ID in PostgreSQL and
by default handles publication. Whole uploads, S3 and existing-object claims keep
their own code paths. Start with a single owner or configure the local
pool below. In the default mode all participating processes must see the same staging volume
on the same host. See independent proxy completion below for private staging.
Cross-host validation and ownership transfer remain outstanding.

1. Provision a dedicated Logic client certificate and a File server
   certificate with a distinct DNS name for the private control endpoint.
   Use the same CA and peer policies on every directory replica. The File
   directory identity and its control listener may use separate keys.
2. In the directory peer map use the File registration certificate,
   role `file`, node `file-1`, address `127.0.0.1:9801` and capabilities
   `3` (open and resume). The address is the **private control listener**.
   Also register the embedded Logic client's fingerprint with role
   `logic`, its own node ID, configured service address and capabilities
   `1`. This client does not advertise a public API. Do not share its
   identity with another running instance.
3. Retain the File client configuration from the previous section.
   Use `privchat-file --proxy --config-file file.json` with the following
   File configuration. Create the session root first. Route external
   proxy chunk and status requests to the HTTP port. Keep complete on
   the embedded application. See the abort rollout below.

```json
{
  "bind":"127.0.0.1:9880",
  "session_root":"/srv/privchat/storage/tmp/uploads",
  "max_inflight":8,
  "control":{
    "bind":"127.0.0.1:9801",
    "certificate":"file-control.pem",
    "key":"file-control.key",
    "ca":"ca.pem",
    "logic_fingerprints":["<embedded Logic leaf SHA256 hex>"]
  }
}
```

4. On the application process set `PRIVCHAT_FILE_OPENER` to a file with
   the following contents. The nested identity is independent of Msg's
   `PRIVCHAT_DIRECTORY_CLIENT`. With no opener configured, the original
   embedded creation path stays active.

```json
{
  "file_node":"file-1",
  "file_server_name":"file-1.internal",
  "directory":{
    "cluster":"example",
    "node":"logic-1",
    "seeds":["127.0.0.1:9101"],
    "server_name":"logic.internal",
    "ca":"ca.pem",
    "certificate":"embedded-logic.pem",
    "key":"embedded-logic.key"
  }
}
```

Logic only uses configured, eligible loopback owners and checks the chosen
generation before sending and after receiving. File verifies the mTLS
client's leaf fingerprint, directory epoch, node, generation, local
health and live lease. The application checks the returned manifest on
its own mount before returning a token. Failure maps to retryable
`ServiceUnavailable` without a second creation on another owner.

The msgtrans selector is `PC/file/open/1`. The 16-byte trace ID stays in
the extension header. The bounded binary body contains the File identity,
issue timestamp, upload credentials and frozen metadata. No file content
or database credentials travel on the link. One ambiguous transport
failure permits an identical retry. A SHA-256 digest in `open-claims`
reserves the upload ID before manifest creation. An identical request
can return the existing expiry. A changed request or missing manifest
cannot re-create the session. File rejects commands outside a 30-second
clock window and sweeps reservations older than five minutes. An
interrupted creation can therefore require a fresh issuance. A separate
SDK request is a new issuance, outside this internal retry guarantee.

To roll back, stop new issuance, drain calls, unset the opener and restart
the application on the same volume. Keep existing tokens on that volume.
The process tests in `file_listener::` cover both File modes and local placement.

Local verification on 2026-12-30 passed 48 File, internal and Logic unit
tests, 23 upload and S3 wiring regressions, two process tests and three
directory integration tests. The proxy case exercised the production token
issuer, a PostgreSQL-backed directory and File with no database settings.
It checked retryable failure before Logic registration, rejection of a
CA-valid unlisted peer and a mismatched generation, identical replies for
different trace IDs, rejection after abort, and byte equality after
embedded publication. This was a debug loopback test. It did not measure
throughput or certify cross-host deployment.

### Local placement across multiple File processes

Run a separate `privchat-file --proxy` process for each owner. Assign
distinct private control ports, HTTP ports, node IDs and certificates.
Use one staging volume with working file locks. All workers in a pool must
serve the same storage policy and have permission to use that volume.
No dynamic storage-source selection is performed. In the opener JSON,
replace the two single-owner fields with `files` while keeping `directory`
unchanged. For example, the following is the pool portion of the file.

```json
{
  "files": [
    {
      "node":"file-1",
      "server_name":"file-1.internal",
      "upload_url":"https://uploads-1.example.org/api/app/files"
    },
    {
      "node":"file-2",
      "server_name":"file-2.internal",
      "upload_url":"https://uploads-2.example.org/api/app/files"
    }
  ]
}
```

Each public HTTPS URL must identify exactly one owner. Route chunk PUT
and status GET to its HTTP listener. For shared staging route complete on each
public host to the embedded application. For private staging route it to
the assigned File owner as described in independent proxy completion. Keep the normal file API URL
configured for legacy and S3 requests. Never balance individual chunk
requests across the pool. Neither directory advertisements nor clients
supply the public URLs. Configuration rejects duplicate nodes, duplicate
normalized URLs, user information, query strings and fragments.

Logic intersects the pool with ready, unexpired File registrations. It
prefers fewer outstanding open calls in this Logic process, rotating ties.
This measures concurrent creation requests only. It does not measure
transfer bandwidth, disk utilization or queueing across Logic replicas.
A failed connection before sending can try another eligible owner within
the connection budget. Once dispatched, retries stay with the exact same
owner and generation. If no owner is usable, issuance returns code 3.

The manifest stores the stable File node ID at creation. On the shared
volume, a different worker returns HTTP 503 for chunk, status and abort.
The embedded handler also rejects chunk and status while remote ownership
is configured. Legacy unbound manifests keep their prior behavior.
If a worker disappears, wait for its lease to expire before assuming it
is excluded from new selection. Existing uploads wait for that node to
return with its original volume. A new lease never moves a session.
Keep old public URLs working for the lifetime of outstanding credentials.
For rollback, drain the workers before restoring the embedded handler
and preserve all existing public routes to that handler.

Local verification on 2026-12-30 passed 45 File and internal unit tests,
six negotiation tests, eleven resumable upload cases and nine S3 wiring
tests. The two-worker case checked the returned HTTPS addresses and used
loopback HTTP for actual transfers. It killed the second worker after
one chunk, waited for directory expiry and observed three new uploads
on the survivor. The survivor refused the old session. The original
worker restarted, accepted the missing bytes and the embedded publisher
stored the exact attachment once. No external HTTPS reverse proxy or
independent storage failure domain was exercised.

### Proxy abort rollout

1. Drain old completion handlers and upgrade every publisher before
   allowing new guarded sessions. An older publisher can commit without
   writing the fence. Keep abort on the embedded application during the
   transition. It can handle both manifest generations.
2. Upgrade File workers. New proxy manifests carry `publication_guard=1`.
   After old sessions drain, route `POST /api/app/files/abort` with
   `X-Upload-Token` to the same worker as chunk and status. File returns
   503 for unguarded proxy sessions. Keep S3 abort on the embedded service.
3. Before rolling back publishers, restore the embedded abort route and
   drain guarded sessions. Preserve the shared staging volume throughout.

Under the session lock, the publisher writes and syncs `publishing.json`
after attachment verification and before publishing the object or recording
metadata. This adds a file and directory sync per publication attempt.
The fence remains until session cleanup. A missing completion marker with
a fence blocks abort and further chunks with HTTP 409 / 20612. Retry
complete to recover through the reserved file ID. If publication cannot
finish, leave cleanup to expiry. A confirmed completion returns 409 / 20614.

File checks the same lease and owner as chunk requests. A busy lock returns
409 / 20612. Deletion holds the lock through parent directory sync even if
the HTTP client disconnects. Missing, expired and bad-secret tokens receive
the same idempotent success envelope as embedded abort. An unavailable
staging root returns 503. File needs no business database credentials.

Local verification on 2026-12-30 exercised wrong-owner rejection, a
wrong secret, lock contention, repeated abort and replay of the original
open command after deletion. Removing the completion marker after a real
PostgreSQL commit blocked abort and writes. Retrying complete returned
the original ID, one row and the original bytes. This simulates a missing
marker without killing the publisher. An unguarded manifest remained
resumable through File while its direct abort was refused.

## Authorized object downloads

The embedded `file/get_url` handler resolves attachment access and the key
against one file record. It passes that same record to URL issuance, so
the path, source, key and display size cannot come from two different
database lookups. Missing sources fail closed. Only an explicitly local
source uses the existing local URL builder.

`privchat-file::download` builds the S3 operator and signs a 15-minute
GET URL. Both bucket paths and virtual-hosted buckets are covered by
offline signing tests. A configured prefix such as `chat/` is removed
once at a directory boundary. It does not alter `chatty/`. The tests
check the signed path, expiry and signature presence without contacting
a bucket. Run `cargo test -p privchat-file download::tests`.

The signer currently runs in the embedded process. The independent File
listener does not expose a URL signing endpoint. Remote authorization,
replica selection and download failover still need integration tests.

## Optional remote S3 download signing

The embedded Logic handler still authorizes each `file/get_url` call and
obtains the attachment key. To delegate URL issuance to an independent
File process, add `"remote_read_sources": [9]` to the existing
`PRIVCHAT_FILE_OPENER` JSON. First configure the eligible proxy File
listeners with `control.read_sources`, an array of S3 storage source
records with explicit HTTPS endpoints, bucket, ID, prefix, region,
addressing style and File-local credentials. Keep the control configuration
private. Enable this only for sources where all signers use the same
authoritative object store. It does not route to asynchronous replicas.

The default lists are empty. For enabled IDs the caller tries live
configured owners within one four-second deadline and never falls back
to a local signature or unsigned URL. Other sources keep the embedded
behavior. The private listener trusts each pinned Logic certificate
to authorize reads for all configured read sources. It checks its lease
before and after signing. Only enable reads for trusted Logic peers.
The upload and read paths share the bounded control listener and TLS
connection pool. No public HTTP signing route is added.

The msgtrans metadata selector `PC/file/read/1` carries the existing trace
TLV. The payload contains the directory epoch, generation, issue time,
source ID, a 32-byte SHA-256 digest of the source namespace, node and
object key. The digest covers the JSON tuple of ID, storage type,
endpoint, bucket, prefix, region and addressing style. Match these fields
exactly across processes. Rotation of credentials does not change it.
File rejects clock skew over 30 seconds. Success carries an eight-byte
big-endian expiry followed by the signed HTTPS URL. Failure is a single
zero byte. Neither user credentials nor attachment keys cross this link.

This step delegates signing. Object publication and the access decision
still use embedded services. Existing URLs can remain valid for up to
15 minutes. Do not use this path where immediate revocation is required.

## Upload publication ownership

The embedded upload handler calls the same modules used to build the
split services. Core owns the file types, size limits and object and
reference metadata. File owns conditional object writes, local and
cross-filesystem publication, directory synchronization and verification
of an existing object. Storage keys must be relative and canonical.
Keep the local storage root and its mount points under operator control.

Logic owns upload records, claim keys, reference counts and placement.
Content and object locks remain scoped to the caller's PostgreSQL
transaction. Reusing a path requires matching plaintext and sealed
digests, lengths, format and key ID. A fresh encryption of the same
plaintext at a different path may reuse the first physical object and
its original key ID. A lock timeout remains retryable.

File verifies the sealed stream against the frozen upload identity for
whole uploads, proxy sessions and S3 recovery. Invalid content gets one
public rejection. Read failures remain retryable. Logic commits S3
placement and the reserved reference in one PostgreSQL transaction and
returns the selected object's canonical metadata, including on replay.
The S3 handler removes a redundant upload only after that transaction
commits. It checks the frozen source, upload owner and ETag. If cleanup
fails, abort cannot discard the committed session. Retry complete to
finish cleanup and restore the marker. A matching final key is retained.

The root HTTP handler still coordinates S3 and whole uploads. Independent
File can complete new proxy uploads through Logic with the opt-in settings
below. File requires no PostgreSQL credentials.

## Independent proxy completion

1. Apply migration 014 on the application database. Configure every Logic
   publication seed as below and add `PRIVCHAT_PUBLICATION_WRITE_DATABASE_URL`
   for a writer on that same database. Grant publication and placement
   transaction permissions and grant-table read/update access. The process
   issuing grants needs insert and expired-grant cleanup permissions,
   attachment digest lookup and sequence access.
2. Set the File peer capabilities to `6` on every Logic seed. On each
   enable `publication_lookup` and add the following `completion` section.
   The session root must resolve to `storage_root/tmp/uploads`. Supply
   private base64url unpadded 32-byte attachment keys by ID. The example
   shows File 2 on source 17. Configure HTTPS bases for all possible deduplication
   winners. The download service must be able to resolve the final object
   for its source even after a worker restart. Private staging alone does
   not provide replicated object storage.

```json
{
  "completion": {
    "source": 17,
    "storage_root": "/srv/attachments",
    "base_urls": {
      "16": "https://media-1.example.org/files",
      "17": "https://media-2.example.org/files"
    },
    "keys": {"1": "/run/secrets/attachment-1"}
  }
}
```

3. Enable `independent_completion` on the embedded issuer with a `files`
   list and per-owner upload URLs. Route chunk, status, abort and complete
   to the assigned worker. Drain legacy sessions separately. To roll back,
   switch new issuance back first and keep old owners, keys and Logic
   writers available until all issued sessions finish or expire.

Set `storage_source_id` on each issuer endpoint to match its worker's
`completion.source`. Use a distinct, persistent ID per independent storage
volume. For example, include the following fields alongside `directory`
in `PRIVCHAT_FILE_OPENER`.

```json
{
  "independent_completion": true,
  "files": [
    {"node":"file-1","server_name":"file-1.internal","upload_url":"https://uploads-1.example.org/api/app/files","storage_source_id":16},
    {"node":"file-2","server_name":"file-2.internal","upload_url":"https://uploads-2.example.org/api/app/files","storage_source_id":17}
  ]
}
```

### Remote issuance on private volumes

To move private proxy digest lookup, ID allocation and grant inserts to
the independent Logic process, add `"remote_grants": true` alongside
`independent_completion` in the opener JSON. The default is false for
existing deployments. Shared staging cannot enable this option.

1. Upgrade every Logic seed and configure a publication writer on the same
   application primary as completion. Grant it SELECT on attachment objects,
   USAGE on `privchat_file_uploads_id_seq`, and SELECT, INSERT and DELETE
   on publication grants in addition to its completion permissions.
2. Register the trusted opener with a dedicated pinned Logic certificate
   and capability mask 8 on every seed. Preserve File mask 6. Never grant
   issuer capability to an ordinary discovery client. The opener advertises
   bit 8 only, so it cannot attract ordinary business traffic.
3. Enable remote issuance on the opener. Drain or replace an old registration
   before changing the peer mask. For rollback, restore the previous issuer
   database permissions and peer configuration before disabling remote
   issuance. Keep completion running for already issued grants.

The issuer uses a separate cached mTLS msgtrans connection to the seeds.
Selector `PC/logic/file-issue/1` and trace ID travel in metadata. The
payload starts with the live directory token. Operation 1 checks a 32-byte
digest, 2 reserves a positive sequence value, and 3 binds the selected
File node and generation, expiry and immutable reservation. No upload
bearer or attachment key goes to the grant writer. Logic validates the
caller lease and checks the target generation before insertion. The
opener rechecks its view before releasing the token. If a response is
lost, a retry can leave an unused file ID. A matching unsealed grant
may be replayed without changing the owner, identity or expiry.

Explicit refusal terminates the request. Unavailability returns a retryable
error without a local database fallback. S3 multipart and whole-file byte
transfers retain their existing paths. This option alone does not remove
the application's other database dependencies.

### Private upload completion callbacks

Apply migration 016 before updating the Logic seeds, then upgrade issuers.
The private upload grant carries a SHA-256 digest of the complete opaque
token. Publication copies it to the original upload row in the same
PostgreSQL transaction. A replay of a grant must match its digest. No
bearer or site key is sent to the publication writer.

With `remote_grants`, an expired or absent local chunk manifest triggers
an issuer-only lookup over `PC/logic/file-issue/1` with the trace ID in
msgtrans metadata. Logic checks the authenticated user, reported file ID,
original upload and digest. A pending grant or a claim reference cannot
satisfy this lookup. The check survives expiry and cleanup of the grant.
An unavailable Logic service produces a retryable error. An existing
local manifest with an invalid secret still fails before the lookup.

Older grants and uploads lack the digest. For those records the missing
session path retains the owner and published file ID check. Legacy
issuers can finish in flight with the original grant frame. New issuers
require upgraded Logic servers for both grant and callback operations.

### Claiming an existing attachment through Logic

With `remote_grants` enabled, use the same publication writer and issuer
identity for `file/claim_existing` and claim-related upload callbacks.
Upgrade all Logic seeds before enabling the option on callers. Grant
the writer permission to read and insert upload references in addition
to its object lookup and sequence privileges.

The mTLS msgtrans selector `PC/logic/file-claim/1` and trace ID travel in
metadata. The bounded request carries the current directory lease, the
authenticated uploader ID, a 32-byte token digest and a lookup or create
flag. Create requests add the plaintext digest and the claimant's file
type, name, MIME type and business type. Each string is length-prefixed
and limited to 2,048 bytes. The original token stays at the application.
Only a registered Logic issuer with capability 8 can call this endpoint.

A lookup by uploader and token digest precedes token validation so a lost
reply can be recovered after token expiry. On a miss the application
validates the credential, purpose, user and digest before requesting a
new reference. Logic uses the existing object lock and unique claim key,
then reads the winning reference. Its filename and logical attributes
belong to the claimant. The callback verifies the exact returned file ID
and bound attachment identity. A failed lookup never authorizes creation
or a local SQL fallback. This path does not change the authorization
rules for downloading a file.

### Download authorization through Logic

With `remote_grants`, `file/get_url` calls the writer on the authenticated
issuer link. The `PC/logic/file-download/1` selector and trace ID travel in
msgtrans metadata. The payload binds the current lease, authenticated user
and requested file. Grant the publication writer read access to messages,
message file references, channels, group members and channel participants.
Update every Logic seed before updating issuers.

Embedded and independent Logic read the upload, attachment object and
authorization facts in a repeatable-read PostgreSQL transaction. A live
message reference and current channel membership authorize access.
Only when no references exist can the legacy message binding apply.
A missing legacy message, a withdrawn reference or a former group
membership cannot authorize downloads. Only the uploader may read an
unbound pending attachment. Decisions use committed PostgreSQL state.

Missing files and denials return no metadata. An unavailable authority
produces a retryable error without local fallback. Authorized replies
bind the requester and file ID and omit the uploader IP, business
binding and site key. The application selects the encryption key and
builds the URL only after authorization. The Phase 3 download stage
runs the four database authorization cases against an isolated,
migrated PostgreSQL instance.

On each application instance keep the default source for embedded uploads
and add a URL mapping for each private volume. For example,

```toml
[[file.storage_sources]]
id = 16
storage_type = "file_node"
base_url = "https://media-1.example.org/files"

[[file.storage_sources]]
id = 17
storage_type = "file_node"
base_url = "https://media-2.example.org/files"
```

A `file_node` mapping has no local operator or filesystem mount. It cannot
be the application default. Serve only finalized encrypted objects through
the corresponding HTTPS origin. Keep staging, manifests and keys private.
The existing authorization and attachment key checks still precede URL
issuance. The File completion response and the application must use the
same HTTPS bases. The source stored on the winning object determines the
download URL, even if another worker later deduplicates against it.
Retain mappings and origins after removing workers from active placement.
The issuer falls back to its default local source ID when the endpoint
omits the ID. Use that only for a common final volume with an HTTPS base.
Remote mappings do not support application-side byte reads or local GC.

File advertises `2` for resume only, `3` for shared staging (resume plus
open bit 1), or `6` for independent completion (resume plus private open
bit 4). Do not advertise both open bits. Discovery and request retries
require the matching readiness bits. With no compatible owner issuance
fails without falling back to local staging. The private open selector
`PC/file/private-open/1` prefixes the existing open payload with the
unsigned 32-bit big-endian storage source ID, within the same 8192-byte
limit. File checks source and key ID before creating a manifest. Legacy
opens keep `PC/file/open/1` and their original payload.

When upgrading experimental private owners that advertised 3, drain
those sessions before switching selectors and capability masks. Use new
node IDs for a parallel rollout. Keep old endpoints pinned until drained.

Before returning the upload token the issuer freezes the session identity,
cluster, source and owner in PostgreSQL until session expiry. No bearer
secret or attachment key enters this table. Each issuance removes up to
16 expired grants. File checks the grant via the mTLS msgtrans selector
`PC/logic/file-publish/1` with trace ID in metadata. It verifies and
publishes the sealed object before requesting the database commit. Logic
checks the lease and locks the exact grant. The sealed digest, reference
and placement commit together. A retry can recover the receipt after a
lost reply. Status can restore a marker but cannot initiate publication.
A crash after object creation and before database commit can leave an
unreferenced object if retries expire. Reconcile those against live grants
and authoritative object references before removal.

## Expired proxy staging

A registered `--proxy` worker checks its volume after acquiring its
lease and then sleeps five minutes between scans. The blocking walk
runs separately from readiness probes. It stops when the local lease
expires, changes identity or loses readiness. The worker checks the
same grant again immediately before removing a session directory.

The embedded sweeper handles unassigned sessions. Assigned sessions
require the matching File node ID and a v1 publication guard. Keep that
owner available through the drain period. A resume-only listener does
not reclaim another process's staging. If retiring a node, retain its
volume and restart its proxy under the same identity to finish cleanup.

Both paths require a positive, elapsed expiry and an exclusive session
lock. They skip S3 and preserve unreadable manifests. A publishing
fence without a matching durable completion marker, conflicting IDs or
unreadable markers require reconciliation. Check the pending and error
counts on File stderr and preserve these sessions for investigation.
Neither sweep deletes final objects or changes PostgreSQL references.
Direct user deletion remains disabled for shared attachments.

## Independent Logic publication checks

Start `privchat-logic --publication --config-file logic.json` with the same
registration configuration as directory-only mode. Keep `DATABASE_URL` on
the directory database. Set `PRIVCHAT_PUBLICATION_DATABASE_URL` only on
Logic to a read-only principal on the authoritative application database
with SELECT on the required columns of `privchat_file_uploads` and
`privchat_attachment_objects`. The publication pool and its four permits
are separate from registration. File caches one mTLS publication connection
per Logic seed. Only connection establishment is serialized. Grant lookups,
commits and recovery checks reuse the connection with per-request trace
metadata and a three-second overall deadline across seeds. Registration
heartbeats use their own connection. Lease validation uses the directory.
Deploy this mode on all seeds before setting `"publication_lookup": true`
in the File proxy configuration. Both sides default to the old behavior.

When a guarded session on its assigned File has a durable publishing
fence but no completion marker, the status route asks Logic to confirm
the reserved file ID, uploader, plaintext size and SHA-256 digest. An
authenticated File uses a separate msgtrans mTLS connection with the
`PC/logic/publication/1` selector and trace ID in metadata. The fixed
112-byte payload contains the directory token (56 bytes), three 64-bit
big-endian values and the 32-byte digest. Logic checks the certificate
identity, File role, live lease, boot, endpoint and readiness before
querying PostgreSQL. Only a matching record returns byte 1. An absent
upload returns 2. Byte 0, malformed replies, mismatches and exhausted
deadlines produce a retryable failure. The caller rechecks its lease.

After positive confirmation File acquires the session lock, rechecks
ownership, token identity, expiry, reserved ID, upload fields and fence,
then durably restores the completion marker before removing staged parts.
Contention or conflicting state returns a retryable error. A negative
reply leaves the fence and payload intact. The client retries complete
to recover the original file ID. File receives no database credentials.
Sweepers skip directories without a usable lock or readable manifest.
Inspect those directories separately before reclaiming storage.
For rollback disable publication lookup on File before reverting Logic
to `--directory-only`.

## Moderation during projection lag

The embedded Logic adapter implements the internal moderation interface
for ordered preflight, ordinary-member lookup and projected message claims.
Msg keeps the original Raft group cursor and the order guard. A pending
mute stores a single target, a sorted list of at most 65,536 ordinary
members or a large-group marker. It holds no PostgreSQL connection pool.
Large groups consult Logic for one sender. A prior claim must go through
receipt recovery. A failed lookup cannot authorize a new denial. Both
ingress paths default to the embedded adapter.

## Remote moderation reads during Raft projection lag

Run every Logic seed with `--reads --config-file logic.json`. Use the same
directory settings as `--directory-only`. Set `PRIVCHAT_MODERATION_DATABASE_URL`
on Logic to the authoritative application database with SELECT on the
required columns of privchat_group_members, privchat_client_msg_registry
and privchat_message_dedup. A lagging replica could turn a prior receipt
into a false denial. Set `PRIVCHAT_PUBLICATION_DATABASE_URL` too when File
needs publication checks. The two pools have separate limits.

Set `PRIVCHAT_REMOTE_MODERATION=1` on registered Raft Msg voters. Both
SendMessage and sync/submit use Logic for projected claims and large
group point reads while an applied mute awaits projection. The initial
roster and other proposal checks still use embedded Logic. Leave the
switch unset for embedded reads. Roll back voters before Logic seeds.

Msg reuses separate mTLS connections for foreground lookups and delivery
work, both independent of registration. The delivery connection handles
up to six concurrent receipt checks and one notification operation.
At most 64 additional receipt checks may wait for a slot before taking
a shared RPC permit. Queueing counts against the original call deadline.
The grant must still match after queueing, connection setup and reply.
A transport failure rotates only the affected connection.
The metadata
selector is `PC/logic/moderation/1` with the original ingress trace ID.
Each call has a 500 ms deadline and there are at most 32 in flight per
Msg. On transport failure the next call rotates seeds. Logic bounds each
lookup to 400 ms including queue time. The msgtrans session actor
awaits its handler. Logic therefore acquires a task permit before
dispatching a lookup and moves its single-use responder into that task.
At most 32 tasks per listener can retain requests or pending replies.
Replies can arrive out of order and keep the original request ID and
metadata trace ID. Registration and projection retain their existing
ordered handlers.

Logic allows eight active reads across
all clients. Delivery checks and notification leases share a limit of
three active operations so they cannot take all four planner connections.
Including waiters, Logic admits up to eight delivery operations and
sixteen other requests. Admission above either class limit fails closed.
Logic acquires the delivery permit before the shared permit. Cancellation
releases both. The live grant check runs after admission so queued calls
cannot rely on an earlier registration.

With `PRIVCHAT_SUBMIT_TIMING` or `PRIVCHAT_LOOKUP_FAILURES` enabled, refusals and timeouts emit a
`logic_read_failure` record with fixed operation, stage and outcome labels.
Msg distinguishes timeout, transport failure and negative replies with
`msg_snapshot_failure`. Burst diagnostics count complete records in the last MiB. They never
print request bodies or SQL errors.

Logic checks the pinned Msg principal, active grant and readiness bit 0. Errors never mean absence
and never trigger a fallback read. Device identifiers are 1–86 UTF-8
bytes without NUL. Legacy keys are reconstructed from authenticated
sender, device and unsigned local ID. A lookup failure returns service
unavailable. The Msg cursor check still precedes any replicated refusal.

## Remote membership preflight

For membership and dedicated mute commands, set `PRIVCHAT_MODERATION_PLAN_DATABASE_URL`
on each Logic seed running `--reads`. Point both moderation pools at the
same authoritative application database on the writable primary. The
optional planner pool has four connections. Its principal must be able
to lock channel and group rows, read PTS and membership, perform the
existing group, membership, participant, membership interval and
user channel and join request writes (including triggers), allocate
group versions and perform the cascade deletes needed by dissolution.
Keep the ordinary lookup credential read-only. Enable
`PRIVCHAT_REMOTE_MODERATION=plan` on registered regional Msg voters
after deploying Logic. Set it back to `1` before removing the planner.

In plan mode the Logic planner also reads the projected channel PTS and
allocates a commit event ID for each new message proposal. Grant the planner
SELECT on `public.privchat_channels` and `public.privchat_channel_pts` and
USAGE on `public.privchat_commit_log_id_seq`. Upgrade every Logic seed before
enabling this Msg build. Requests use operation 20 on the existing authenticated
msgtrans connection. The trace stays in metadata. The response echoes the
channel and membership version and supplies two positive signed 64-bit values.
The planner only serves matching channel versions. Missing or mismatched
responses return a retryable error before Raft admission. Msg never retries
the allocation on its own pool in plan mode.

Position requests use separate per-seed connections. With multiple Logic
seeds a failed transport can switch once under the same grant, channel lock
and membership version. The first attempt gets 60% of the remaining 500 ms
budget. A returned refusal or malformed reply ends the request. If both
servers allocate, only the accepted response supplies an event ID to Raft.
Diagnostics count timeout, deadline, transport and refused responses under
`msg_position_failure` without logging the request.

Msg retains the channel lock, validates any pending Raft prefix and calculates
the final PTS. A discarded allocation can leave a gap in the event ID sequence.
The planner never advances channel PTS. Device, recipient and attachment locks
still use the coordinator transaction. The joint crash test requires evidence
of the versioned planner query after Logic replacement and before Msg loss.

In plan mode Logic also confirms group posting denials on the primary.
Msg holds the channel and ordering guards across the projection barrier,
the call and the Raft submission. Logic locks membership and policy rows,
rechecks posting permission and returns the membership version only for
a current denial. A stale denial, lost lease or unavailable planner results
in a retryable policy failure. Msg does not submit a denial in that case.
For duplicate receipts, the same planner checks the authenticated user,
device UUID and session version under a shared row lock. A missing,
revoked or superseded session is unauthorized. A failed RPC cannot
authorize a retry or fall back to a local read. New sends retain the
transactional device lock through the proposal decision in Msg.
Upgrade Logic before Msg to support both new moderation selectors.

Msg holds the existing order guard and drains earlier projections. The
request authenticates the current Msg lease. Supported actions include
member mute and unmute, expiry with an expected deadline, a dedicated
group mute toggle, direct join, leave, role change and ownership
transfer. The extended request also covers QR joins and rotation,
application creation, rejection and expiry, approval, mixed policy
updates and dissolution. The planner uses the original invitation and
operator fields.
A missing inviter or operator remains reserved for the existing trusted
internal call paths. Logic plans and executes the mutation inside a
rollback-only transaction. Sequence values may be consumed even on
rollback. A successful 43-byte reply supplies the timestamp, membership
version, PTS, owner, group version and previous role. The signed role
value -1 means absent. Conditional expiry, duplicate join, repeated
leave and an approval without a current pending request may return a
no-op. Dissolution appends three signed 64-bit version ceilings for
group, member and entity recovery. All three must be nonnegative.
Msg reconstructs the existing WAL command
from its original intent, validates it and submits through Raft. A
failed preflight never retries against the local pool. Projection
still checks the predecessor before applying the change.

In plan mode, the pending group mute keeps a lookup marker and queries
Logic for the sender during projection lag. It never copies a full
roster over the network. The projection writer still uses embedded storage.

Extended requests use operation 4 under the same msgtrans selector.
The 73-byte prefix includes the directory token, operation, channel and
subject. The remaining bytes start with version 1 followed by the
existing Change enum encoded with bincode 1.3, big-endian fixed integers.
The version and change together are limited to 64 KiB. Trailing data,
unknown versions and operations with a dedicated short encoding are
rejected. Preserve enum ordering and field layout for that version.
The original 160-byte request limit remains on listeners without
a planner. Deploy all Logic seeds before enabling the new voters.
The Raft WAL and client protocol remain unchanged.

## Initial group membership

With `PRIVCHAT_REMOTE_MODERATION=plan` the regional coordinator holds
its existing ordering guard while independent Logic prepares group
creation. All other regional deployments use the embedded Logic planner.
The caller canonicalizes member IDs, includes the owner exactly once
and generates a 16-character QR key. Logic checks the roster, capacity
and metadata independently. It locks the selected users for the preview,
rejects missing users and disallows system and personal assistant accounts
as invited members. Caller input cannot change these exclusions.

Operation 10 uses the existing authenticated msgtrans moderation link.
The payload after the operation byte is version 1 followed by fixed-size
integer, big-endian bincode fields in this order: owner (u64), capacity
(u32), sorted member IDs, name, optional description and QR key. The
request including version is limited to 64 KiB. The response uses version
1 and the existing CreateGroup command with a 256 KiB limit. The client
checks every original field, strictly increasing versions and the exact
roster before Raft submission. Trace IDs stay in metadata. A rejected,
malformed or unavailable response aborts the request without local retry.

Grant the planning principal access to lock users for shared reads,
allocate channel, group, group member and channel entity versions, and
preview the six inserts (groups, members, channels, participants, user
channels and membership intervals), including trigger permissions.
Deploy all Logic seeds first. A successful preview rolls back all six
tables. Sequence reservations can leave gaps. Only the projected Raft
command installs the group. The regional cache then loads the projected
channel from Logic.

## Regional channel snapshots

The regional channel lookup and sender policy check use independent
Logic in plan mode and embedded Logic otherwise. Operation 11 on the
moderation link takes a positive channel ID and a sender ID as two
big-endian signed 64-bit integers. Zero requests a complete snapshot.
The reply starts with version 1 and carries the channel ID, optional
sender and optional snapshot using fixed-width big-endian bincode.
Missing channels are explicit. Errors and mismatched subjects cannot
populate the cache. The link never falls back to local SQL.

Complete reads use one read-only repeatable-read transaction on the
projection primary. Direct membership comes from the two channel user
IDs. Group policy and active roles come from groups and group members.
A stale participant cannot restore a departed user or grant elevation.
An active participant supplies nickname, permissions and join time.
The later mute deadline applies. The response rejects more than 8192
members or more than 1 MiB on the wire without returning a partial roster.
Deploy all planning seeds first and grant SELECT on channels, groups,
group members and participants. Check these bounds before enabling
plan mode for an existing installation.

Sender-only reads use one SQL statement and require both membership
and an active delivery row to include the sender. No other group member
or group policy is returned. This result never enters the channel cache.
The existing proposal checks and pending Raft changes still apply.
The snapshot describes projected state, not a barrier for unprojected
writes.

Regional user lists read active participants in ascending pages of 256 IDs
(operation 12 in plan mode). Grant the planner SELECT on
`privchat_user_channels` for hidden, pinned and muted flags. Logic verifies
the direct pair or active group membership even when delivery rows lag.
Msg refreshes rosters with at most four reads in flight per list and
checks membership again. Entity and read cursor sync propagate read errors.
The legacy best-effort list helpers return an empty list on failure.
Pages and rosters use separate projected reads. A concurrent join behind
the cursor can appear on the next refresh. Other participant queries
retain their own retrieval paths.

## Projected read cursor pages

In plan mode grant the Logic planner SELECT on
`privchat_channel_read_cursor` as well as the channel and membership tables.
Upgrade Logic before Msg. Operation 13 uses the existing authenticated Msg
lease and trace metadata. Embedded deployments call the same Logic query.
A page reads channel type, reader, PTS and version together in one PostgreSQL
statement. It returns up to 200 entries plus one lookahead row. Only the last
delivered version advances the client cursor. No channel roster is loaded.

Personal cursors remain available as history. A direct peer must match the
channel pair. A group aggregate requires both an active participant and
active group membership. Reader zero denotes the maximum PTS of all other
readers, including older cursors when the newest update has a lower PTS.
A failed remote read fails sync without advancing its version. The result
can lag Raft until projection catches up.

## First direct delivery acknowledgments

Deploy the Logic planner before enabling Msg plan mode. Operations 17 and
18 require SELECT on `privchat_messages`, `privchat_channels` and
`privchat_message_delivery_receipts` on the projection primary. Both calls
use the authenticated Msg lease and the same trace in msgtrans metadata.
No client protocol, WAL image or table layout changes are required.

Msg serializes acknowledgments by message, crosses the delivery barrier
and asks Logic for the direct pair. A group, sender echo, unrelated peer
or existing receipt produces no proposal. Msg checks the dispatch channel
before submitting `Image::Delivered`. The first projected receipt wins,
regardless of timestamps. Logic verifies all six fields for the ACK caller.
The session ID retains all 64 bits. A lease change between lookups,
a mismatched reply or an unavailable planner fails that lookup without
falling back to Msg SQL. Standalone uses the same direct-pair constraint.

### Recovering delivery notifications

Apply migration 015 before deploying Logic and Msg. Existing receipts stay
terminal. The Logic planner account needs SELECT and UPDATE on
`privchat_message_delivery_receipts`. Deploy Logic before enabling the
new remote worker. Stop old coordinators before switching writers.

The winning INSERT also saves the message PTS and schedules the sender
notification. Replay cannot requeue an existing row. Wakeups coalesce
for 15 ms before a claim. A full batch immediately starts another claim.
A wakeup reduces
latency, while a one-second poll recovers lost wakeups after a crash.
The serving coordinator claims up to 32 rows for 30 seconds, with at
most 16 concurrent routes per batch. Remote claims and completions use
authenticated Msg leases over msgtrans. A replacement lease cannot finish
an earlier batch. Notification state is local dispatch bookkeeping outside
the Raft log.

A successful route to any sender session completes the notification.
This measures socket handoff, not SDK persistence. Failed or offline
routes retry with exponential delays from 2 to 1024 seconds. The worker
discards notifications older than 24 hours at claim time, retaining the
receipt. A crash between handoff and completion can repeat a push, as
can rebuilding a recent receipt from an archive. The SDK applies the
delivered transition once per stored message.

## Cursor advancement and notification targets

Upgrade all Logic planning seeds before Msg. In regional plan mode,
operation 15 receives the requested and visibility-clipped positions
under the Msg ordering guard. Logic locks the channel and PTS rows on
the projection primary. It rejects an excessive request even if clipping
would put it in range. A duplicate returns the existing position.
For a new position Logic validates the exact cursor and unread image
by applying it and rolling the transaction back. Sequence gaps from
abandoned previews are possible. Only Msg can propose the image. Cache
updates wait for projected submission. A failed remote attempt never
switches to local SQL. Standalone uses the embedded Logic upsert.

In addition to the read grants below, the planner needs SELECT on
`privchat_channel_pts`, `privchat_commit_log` and
`privchat_message_dispatch_recipient`, UPDATE rights for locking
channels and PTS, INSERT/UPDATE on cursors and user channels, and USAGE
on `privchat_channel_read_cursor_sync_version_seq`. Apply migration 006
before using the planner.

After releasing the ordering guard, Msg requests operation 16 for each
page of up to 256 authors. Logic uses the direct pair for direct receipts.
For groups it considers distinct active authors of visible messages in
the newly covered interval. The two highest reader positions suffice
to exclude each author's own position, including tied maxima. Only
author IDs and aggregate positions return to Msg. Delivery keeps reader
and sender identifiers zero on group notifications. Each page uses a
fresh projected snapshot. Cursor sync remains the recovery path if a
notification fails after the cursor has committed.

## Read receipt counts and reader lists

Operation 14 serves both RPCs through the same Logic implementation.
Deploy the planner before Msg. In addition to cursor and membership
access it needs SELECT on `privchat_messages`,
`privchat_channel_membership_interval` and the `user_id`, `display_name`
and `avatar_url` columns of `privchat_users`. Msg supplies the authenticated
requester and server retention setting. The public RPC checks the
configured receipt mode before issuing a query.

Logic opens a read-only repeatable-read transaction per request. It
checks the message sender, channel, current access, revocation and
deletion. The fixed expiry on the message takes precedence over the
legacy send-time fallback. Logic rechecks expiry before returning a
successful result. This is a projected snapshot. Revocations and exits
become visible once their projection commits.

An eligible recipient has an interval with `joined_pts < message_pts`
and no exit before that message. Counts include distinct eligible
recipients across all pages. A count-only request (limit zero) returns
no identities. A list request selects up to 100 readers ordered by user
ID, loads public profiles in one batch and uses one extra ID to determine
`has_more`. Later pages have their own snapshot. Refresh from the start
to see new readers below the last ID. A failed remote query never falls
back to a cached roster or an empty successful result.

## Direct conversation creation

In a single Region with `PRIVCHAT_REMOTE_MODERATION=plan`, Msg holds the
regional ordering guard from the sorted user pair lookup through projected
readback. Logic checks for an existing direct channel in either direction.
For a new pair the planner reserves a channel ID and three ordered versions,
previews the channel, both participants and both user rows, then rolls the
transaction back. PostgreSQL sequence gaps after a failed preview are
expected. No conversation is published by the planner. Msg reconstructs
the existing CreateDirect command using the original source fields and
submits it through Raft. The native WAL container format is unchanged.

An existing channel missing either user view now produces a RepairDirect
command. Logic freezes the timestamp and sync versions of just the missing
rows. Msg submits it to the channel partition and waits for projection.
The writer rechecks the pair under a shared lock. Inserts never overwrite
existing state. A healthy reopen needs no repair command and consumes no
sync version. Repairs keep the channel ID, return created=false and do not
advance PTS. Assistant provisioning already carries its own repair in the
relationship command. Neither regional path performs a follow-up insert
from ChannelService.

Use a planner principal on the projection primary with SELECT on channels and user channels,
INSERT on channels, participants and user channels, and USAGE on the
channel ID and channel entity version sequences. Stop writes and upgrade
all voters, planning seeds and projection workers together before reopening
traffic. Old binaries cannot apply RepairDirect. Do not restore a WAL
containing this command with an older reader. An unavailable planner or readback fails
the request without a local retry. A lost response after projection can
be retried with the same pair. A new Msg process still needs database
access for other operations, including message admission. Embedded regional mode calls the same Logic
preview and read routines directly.

Operations 8 and 9 use the leased Msg moderation connection with the same
trace ID in msgtrans metadata. Both carry two positive ascending signed
64-bit user IDs in big-endian order. Operation 8 adds two optional UTF-8
strings, each prefixed with a 16-bit byte count (65535 means absent).
Source and source ID allow 64 and 256 Unicode characters respectively.
An existing response carries tag 1, the pair and the channel ID (25 bytes).
Tag 2 adds creation time in milliseconds and three increasing versions
(57 bytes). Tag 3 adds repair time in milliseconds and two signed 64-bit
sync versions in ascending user ID order (49 bytes). A zero preserves the
existing row. At least one version must be positive and the two must differ.
Operation 9 requires both projected user views and supplies the channel ID and returns version 1
plus a bounded fixed-integer big-endian bincode DirectRow. Both ends
verify the pair and the projected channel ID. A group cannot satisfy
this read. The service caches the validated direct members without
loading the participant projection again.

## Approval reads

With `PRIVCHAT_REMOTE_MODERATION=plan`, the approval repository sends
record lookups, pending checks with the current QR key, expiry scans,
group queues and user history to Logic. Give the moderation read
principal SELECT on the join request table and the group ID, status,
join policy and QR key on the same primary. The planner checks these
permissions at startup. A failed lookup never falls back to local SQL.
The embedded modes use the same Logic queries in process.

Operation 5 carries a leased Msg token and a versioned binary query.
Pages contain up to 64 rows, ordered by descending creation time and
request ID in byte order. The reply budget is 512 KiB. A row that
cannot fit fails the read. Msg checks the requested subject and cursor
before accepting a page. Regional lists hold a shared order guard from
the projection barrier through the final page so membership writers
cannot reorder the result. Expiry scans return at most 128 IDs.

Only the embedded non-Raft startup path hydrates the approval cache.
Regional servers skip that snapshot because projection recovery can
still change pending rows. Their reads use the current projected state.

## Regional projection ownership

Logic owns the archived business image format, validation, partition-key
selection, retired IDs and PostgreSQL replay. Msg still selects the
committed WAL prefix and submits proposals. Both sides share the original
partition hash. The root crate re-exports the image for embedded callers.

The Logic adapter can probe a fenced cursor or apply up to 32 prepared
entries. A write compares the previous index and log term under the
same row lock that checks writer identity and coordinator term. For
multi-group writes Logic recomputes the partition and checks its owner
and epoch. A failed suffix rolls back prior changes and the cursor.
After a lost reply the sender must probe and compare with its local WAL
before resuming. Replaying a stale batch cannot count as a receipt.

## Opt-in remote projection for one Region

The default Msg projector remains embedded. For an isolated rollout,
use the existing four service binaries and the following settings.

1. Start Logic with `--reads --config-file PATH`. Configure a separate
   private `"projection_bind": "127.0.0.1:9151"` in the Logic JSON
   (replace loopback for a private network). Set
   `PRIVCHAT_PROJECTION_DATABASE_URL` to the same writable PostgreSQL
   database used by Msg. Keep the usual directory and read credentials.
   Only allowlisted Msg certificates can use the projection listener.
2. Configure the existing `PRIVCHAT_DIRECTORY_CLIENT` on every Msg voter.
   Set `PRIVCHAT_PROJECTION_SEEDS='["127.0.0.1:9151"]'` to the private
   projection addresses. Use the same TLS name and CA as the directory.
   Configure only endpoints for this cluster and its database.
3. The elected Msg marks its existing single-writer PostgreSQL session
   with a second advisory lock derived from the cluster, node, boot UUID
   and coordinator term. Logic checks both locks belong to the same
   backend in the projection database. A directory lease alone cannot
   grant write access. Logic needs the bootstrap DDL privileges for the
   cursor, retired-ID, route and projector tables, projection DML
   permissions and SELECT and UPDATE on the repaired sequences.
   A live lease with readiness zero permits catch-up before admission.
4. Check the new term and persisted prefix in PostgreSQL before
   admission. Do not use a directory lease alone as proof of ownership.
   To roll back, stop the remote writers, unset the seed list on all
   voters and restart with a fresh coordinator term. A network failure
   never switches the worker to the embedded writer automatically.

The dedicated msgtrans listener uses mTLS and the metadata selector
`PC/logic/projection/1`. A probe and its write share a trace ID in
metadata. The binary request carries a lease, identity, slot index,
writer term and up to 32 routed WAL images in the existing archived
format. Requests are capped at 5 MiB. A successful reply returns the
exact persisted index and log term. A lost receipt requires a new probe
and Msg WAL verification. A stale fence stops the projection worker.
A failed transport attempt rotates to the next seed on retry.

Bootstrap uses the metadata selector `PC/logic/bootstrap/1`. Logic
returns durable positions and proposed slot terms. Msg verifies each
position against its own WAL or archive before sending one complete
proof vector. No transaction spans a network round trip. Logic locks
all slots, compares the proof with the current database, checks session
ownership again and commits the cursor changes and per-slot boot
bindings together. If the finish receipt is lost, a retry must match
every identity, position, log term, writer term and boot binding.
Msg publishes no persisted index before this receipt. A fresh database
requires Msg to verify the initial WAL prefix before any schema creation.

After the startup read barrier, Msg sends the coordinator term and
one verified persisted index per slot to the same listener. The selector
is `PC/logic/recover/1`. Logic locks all cursor rows in slot order and
checks the registered writer against each slot term. It rejects a
missing slot, a different boot or a database behind any supplied index.
Logic validates the directory before repairing sequence floors. The
reply includes the coordinator term, group count and 4096 ordered
owner/epoch pairs for multiple groups. A single group has no directory.
Msg independently validates the reply before admitting Gate traffic.

The slot-one binding records the last successful recovery term in
`recovered_term`. A lost response can be retried against another Logic
seed within the original 60-second budget. A retry after commit reads
the directory without repairing sequences again. PostgreSQL sequence
updates survive transaction rollback, so repair only advances floors.
An older coordinator or boot cannot repeat the operation.

Upgrade every projection listener before enabling this path on voters.
Msg still holds the application writer session for legacy business
operations. Those SQL paths and the session lock require PostgreSQL
access until the remaining application migration is complete.

### Remote projection release checks

The Phase 3 preflight builds and hashes the monolith, Gate, Msg, Logic,
File and the test executables. The file stage runs the frozen
`examples/file_listener_test` harness against the built Logic and File
processes. This harness is only in the acceptance profile. The two
shipping modes retain their original binary lists.

The stage starts a private Unix-socket PostgreSQL instance and runs
`privchat-logic migrate` on separate application and directory databases.
It requires all five named File cases to pass serially. They cover
legacy session resume without File database credentials, proxy creation,
placement after worker loss, private staging and deduplication across
two private volumes. An empty filter match, missing case or duplicate
result fails the stage and the independent audit. The token issuer in
these tests runs in the harness.

The remote projection crash stage registers two private File workers
with the same Logic process used by both Gates and three Msg voters.
Each worker has its own volume, HTTPS read origin and source ID. The
Rust harness calls the application token issuer with a separate Logic
identity and a closed application pool. It uses a separate audit pool
for assertions. Both grant insertion and sealing must go through the
independent Logic writer. A different user requests each published attachment
again and concurrently redeems the claim token twice. A fresh token store
must recover the same ID. The checks reject a wrong user, a mismatched
digest and a callback naming the original upload. SQL independently checks
the claimant, filename, physical object and reference count. No new grant
is allocated for a claim. This probe does not establish client RPC
availability through a failed Msg.

The fixture rejects the first grant insert after File opens the session.
Issuance must fail without returning a bearer. Two subsequent requests with distinct
attachments must reach different workers. Each receives a 64 KiB chunk
before the fault, another after SIGKILL and a third after the replacement
coordinator and unread replay are observed. Wrong-volume writes must fail.
Repeated chunks must preserve byte counts. Immediately after SIGKILL,
the harness also issues a third token and publishes a whole attachment
before asking the runner to discover the new leader. The actual election
may already have finished.

The final two sessions publish after coordinator recovery. Every completion
is repeated and must return the reserved ID and expected source. The
harness compares ciphertext on disk with the uploaded bytes and checks
plaintext digests and sealed grants in PostgreSQL. A database trigger
requires grant sealing through the independent Logic publication pool.
The audit requires publication counts of 0, 1 and 3 at the three checkpoints.

The crash and burst scenarios exercise messaging. Two stages use real directory registration,
two Gates, three voters and an independent Logic process. Use the same
isolated build profile for the server, the SDK accounts executable and
the server example `raft_native_probe`. The Phase 3 build includes the
probe. Manual builds must put it in the same profile's `release/examples`
directory. The two-group crash tests run it against Gate before killing
the coordinator. It registers an ephemeral account, opens a Direct and
sends each of pin, mute and hide twice. The harness checks the planner
and projector sessions, the channel partition on all voters and the
persisted flags, timestamp and version before and after replacement.

```sh
export PRIVCHAT_CAPACITY_BUILD="$profile"
bash scripts/gate-msg-e2e.sh multi --raft-release --raft-groups 2 --acceptance crash --remote-projection
bash scripts/gate-msg-capacity.sh raft-remote-burst 3
```

The fixture enables remote moderation planning and uses distinct
PostgreSQL application names for Logic's projection and planner pools. A test trigger rejects commit inserts from other
pools. This tag is test evidence only. Runtime authorization uses the
certificate, live lease, boot binding and locked cursor.

The crash stage first queues an extra direct message from the SDK.
A fixture trigger defers the winning receipt's notification before any
worker claims it. The harness observes the committed receipt before
arming the lost-ACK fault. After cross-Gate recovery it releases only
that pending row. The SDK must raise MessageDelivered with the original
local ID, server ID, channel and delivery timestamp and persist the
delivered flag. The completion transaction must use Logic's planner
pool and the replacement coordinator's live Msg lease. This tests the
commit-to-claim crash window. It does not prove exactly-once delivery
after a socket handoff.

For the second message the crash stage drops the client receipt, stalls a quorum-applied
message before its first database commit and kills the coordinator.
The replacement must have a different node and boot, advance both
writer terms and project the original message exactly once. The trigger
captures the replacement owner in the same transaction. Additional
triggers require Logic to change the cursor term, projector binding
and recovery marker on handoff. After replay, the SDK must switch from
Gate 0 to Gate 1 and recover the same message ID and PTS. The test
requires a new device session check with a shared row lock from the
Logic planner after the replacement is ready. Only the local fixture's
planner enables statement logging, with parameter logging disabled.
The audit retains the verification result and excludes database logs.
SDK recovery,
unread state, drain and all three applied prefixes are checked before
the stage can pass.

The burst stage injects a projection rollback, checks 400 durable
messages per run and alternates one and four Raft groups for three
rounds. A trigger rejects delivery receipt inserts from any pool other
than the Logic projector. Each remote run must record at least one first
ACK and validate the distinct message IDs, direct pairs, sender, channel
and timestamps of all observed receipts. Every completed notification
must match an authenticated owner recorded in the completion transaction.
Each run requires at least one such handoff. This count measures routes
to sender sessions. Only the crash scenario checks the SDK transition.
The paused client may leave
some messages unacknowledged. Each run requires all three unaffected senders to finish within
12 seconds and P99 below 1000 ms including PTS lookup. The embedded
capacity stage remains separate. Neither stage certifies 24-hour
stability of the remote path.

### Notification handoff run on 2026-12-30

Local macOS run with server 561be82 and SDK driver 22fd60d, two Gates,
three voters and independent Logic. The diagnostic Release build used
32 codegen units and disabled LTO. In the two-group crash case voter 1
was killed and voter 2 completed the notification. SDK recovery and read
reconciliation took 22.539 s. All three applied prefixes matched at
[33, 15]. This was a local fault test with other jobs on the same host.

The six-run remote burst gate **failed**. The first four runs passed.
In round 3 the single-group worker exited before all ACKs with protocol
code 3 (ServiceUnavailable). With four groups only two of three unaffected
senders finished within 12 seconds. P99 was 499.405 ms. That run verified
400 commits, 300 first ACKs and 299 notification handoffs. These results
do not establish production capacity or a root cause for the refusal.

### Isolating delivery traffic on 2026-12-30

The diagnostic rerun localized a code 3 refusal to channel snapshots.
With the original synchronous session handler, the lock test timed out
before three delivery queries could reach the locked receipt table.
With bounded asynchronous handlers and the client budgets, the test
observed three blocked queries, read the sender's channel snapshot
before unlocking and completed all eight receipt lookups afterwards.

Deploy the Msg and Logic changes together. A diagnostic run with only
the Logic change and the previous Msg failed all six bursts, with
delivery admission refusals and a channel snapshot failure in each.
The failure counts do not prove that every snapshot error came from
the same cause.

The joint diagnostic Release used SDK 22fd60d, 32 codegen units and
LTO disabled. The crash run switched from voter 1 to voter 3. Remote
notification recovery, SDK reconciliation and all three applied prefixes
passed in a run with 21.323 s recovery. The six bursts committed 2,400
messages. All six P99s were under one second and none reported a
snapshot refusal. **Five of six runs passed.** The last four-group run
had a P99 of 575.110 ms and the unaffected workers needed 13.088,
12.807 and 12.321 seconds for 100 sequential sends including head
lookups. All missed the 12-second gate. The SDK recorded queue waits
during both timeline application and delivery processing. These local
measurements include other host load. No production capacity or
24-hour stability claim follows from them.

### SDK receipt coalescing under remote projection

The same diagnostic server binaries as the previous run (fe7ea20)
used SDK a237044. Text pushes can share one local transaction with a
trailing run of same-channel delivery receipts. The existing 16-frame
and 256 KiB bounds still apply. Counters exclude mixed transactions
from the separate text and receipt totals. This changes no server
storage, acknowledgement or durability requirement.

Leader replacement 1 → 3 recovered in 21.432 s with matching applied
prefixes [33, 15] on three voters. All six bursts verified durable
projection of 400 messages each. SDK samples recorded 108 mixed
transactions covering 656 texts and 367 receipts. **Five of six runs
passed.** The final four-group burst reached P99 943.685 ms. Workers
1–3 needed 17.267, 16.749 and 17.439 seconds, missing the 12 s gate.
The one-minute host load was 16.23 and another Release build overlapped
this run. Voter 1 averaged 19.840 ms per journal flush. The measurements
cannot isolate the effect of the SDK change or establish capacity.

### File preflight validation

A local optimized harness with 32 codegen units and LTO disabled ran
all five File cases against the diagnostic Logic and File binaries from
fe7ea20 in 109.07 s. The verifier accepted the five distinct case records.
This validates the File stage separately. A full preflight still requires
every artifact to come from the same frozen build.

### Repeat of the mixed SDK burst

The repeat used the same diagnostic binaries (server fe7ea20 and
SDK a237044) after waiting for active rustc processes to exit at
startup. The original 12 s unaffected-worker and sub-second P99 gates
were unchanged. All six runs passed and verified 400 projected commits
each. The P99s in milliseconds for one and four groups respectively
were 78.794 / 149.041, 79.513 / 158.655 and 71.155 / 146.054.
In the last four-group run the unaffected workers finished in 5.845,
5.840 and 5.761 seconds at one-minute host load 7.05. The earlier
failure remains relevant under contention. These runs use a shared
host and cannot attribute the difference to a single change.


### Combined File and Msg recovery probe

The local diagnostic Release (server fe7ea20, SDK a237044) changed
coordinator from voter 1 to voter 2. Both uploads reached 65,536,
131,072 and 196,608 bytes each across the three checkpoints. The SDK
recovered the original message ID after losing its acknowledgement,
with one commit and reconciled reads in 12.819 seconds. All three
voters agreed through applied prefixes [33, 15]. This was a single
fault run with a single Logic process.

### Private-volume issuance and publication during coordinator replacement

The diagnostic run used a rebuilt application test harness, SDK a237044
and the existing fe7ea20 service binaries. Logic's private opener now
returns the File response only after its PostgreSQL grant commits.
The deliberately rejected first insert produced a retryable error. The
two original uploads reached 65,536, 131,072 and 196,608 bytes each.
The third upload was issued and published between confirmed SIGKILL and
observation of the new coordinator. Published reference counts were
0, 1 and 3. Repeated completion returned the same ID for each attachment.
Coordinator 1 was replaced by 3. Message reconciliation took 22.927 s
and the three voter prefixes agreed through [33, 15]. The separate five
File regression cases passed in 106.29 s.

The issuer in this probe is the production application function inside
the test executable. It still accesses PostgreSQL through embedded Logic.
This result does not certify a database-free Msg or a full frozen release.

### Remote grant writer validation

With the application issuer pool closed, the rebuilt Logic process
handled digest misses, file ID allocation, grant insertion and sealing.
The fixture's first insert was rejected. Subsequent uploads reached
publication counts 0, 1 and 3. All three repeat lookups returned claim
tokens without issuing new grants. The separate audit pool observed
the expected rows. Coordinator 1 was replaced by 2 with message recovery
in 22.764 s and matching applied prefixes [33, 15]. The five independent
File cases also passed in 104.06 s.

This diagnostic build used the new Logic and application harness,
existing Gate, Msg and File binaries from fe7ea20 and SDK a237044.
It covers private proxy issuance only. The full release still requires
a single frozen build and both long-running acceptance paths.

### Remote claim recovery validation

With the application pool closed, the two File owners reached publication
and cross-user claim counts of 0, 1 and 3. Each pair of concurrent claims
returned one new file ID, shared the original object's bytes and retained
the claimant's filename. Recovery with a fresh token store returned that
same ID. The callback rejected the original uploader's ID. The application
test also rejected the wrong user and digest before creation.

The diagnostic Release rebuilt Logic and the application harness with
Gate, Msg and File from fe7ea20 and SDK a237044. Coordinator 1 was
replaced by 3 with message reconciliation in 12.117 s. All three voters
agreed through [33, 15]. The five independent File cases took 107.46 s.
This local fault run does not cover a database-free Msg process.

### Channel snapshot reconnect policy

The local direct soak of ca479d4 stopped after 54 completed batches
with code 3 (channel snapshot unavailable). The error alone does not
identify a transport failure, a lease change or a Logic refusal.

For channel snapshots, heads and both receipt reads with multiple Logic seeds,
Msg can repeat a failed
connection or transport exchange once within the original 500 ms deadline.
The first attempt gets 60% of the remaining budget so a silent TLS peer or
stalled RPC leaves time for another seed. A slow healthy primary can therefore
be abandoned early, even when the backup is unavailable. Single-seed reads
retain the full budget. Msg keeps the same admission permit, encoded request, trace metadata and
Msg grant. Failed connections are evicted by identity so a concurrent
replacement survives. The normal seed rotation supplies the next connection.
A changed grant, an expired budget or a completed response ends the exchange.
Logic refusals and invalid snapshot bodies remain errors. No local database
fallback is enabled. Other operations, including event ID allocation, receive
no additional attempts. Diagnostic snapshot failure counters count attempts,
including failures followed by a successful retry.

The retry policy test exercises synthetic exchange outcomes. Reproducing
the soak failure and meeting the full duration gate require separate runs.

The integration case `remote_moderation_checks_claim_role_and_lease`
also exercises two local Logic processes and a PostgreSQL database.
It cuts the established msgtrans mTLS tunnel to the first process while
leaving Msg registration live, changes a nickname and issues one snapshot
call. Only the second process is reachable through the configured read
seeds. The returned nickname must reflect the change and the Msg grant
must remain identical. The test repeats these checks with a stalled TLS
handshake and a stalled established tunnel that stays open. Use a fresh
disposable database for each run.

```sh
cargo test --locked -p privchat-logic --features directory-link --test directory -- remote_moderation_checks_claim_role_and_lease --ignored
```

Set `PRIVCHAT_TEST_DIRECTORY_URL` before running the command. The case
applies its own migrations. With the same test and rebuilt dependencies,
ce0da14 returned a connection error and 0690d24 passed. This establishes
recovery from an interrupted read connection in a local fixture. It does
not attribute the earlier soak failure to a particular cause.

Phase 3 now requires the `directory` preflight before the File checks.
The runner copies each deployment binary before building test targets,
which can relink the same names with different features. It hashes the
directory harness alongside the release binaries. The harness launches
both Logic processes from the frozen release via `PRIVCHAT_TEST_BIN_DIR`.
Only the private Phase 3 fixture contains the harness. The monolith and
split delivery lists are unchanged.

To repeat this check on a built profile, run
`python3 scripts/phase3_file.py "$profile" --directory`. The runner
starts private PostgreSQL, applies the release migrations and selects the
exact ignored case. The combined audit requires the matching profile,
one named success and zero skipped or failed cases in `directory.log`.
An older profile without this stage cannot satisfy the new audit.

### Privacy and ordered send authorization

The Logic crate owns the privacy defaults, stored settings parser, field
patches, PostgreSQL access and platform username search setting. The root
service retains its existing public types through re-exports. Ordinary
message proposals call Logic's send policy under the coordinator's existing
transaction and ordering guards. The same parser now handles the privacy
API and direct messages from non-friends. Assistant ownership, blocks,
friendship status and group posting rules remain part of that decision.
The coordinator still controls the account write, commit and rollback.
These calls are embedded. Moving the lock lifetime across a remote call
remains outstanding.

Missing fields inherit their defaults. Unknown keys are ignored. An explicit
JSON null in a known boolean field now fails validation, as do strings and
numbers. Before upgrading, check for affected accounts with the following
read-only query. Repair the affected fields through the normal privacy patch
using the account's intended values. A malformed remaining field causes
the patch transaction to roll back.

```sql
SELECT user_id, key
FROM privchat_users
CROSS JOIN unnest(ARRAY[
  'allow_add_by_group', 'allow_add_by_card', 'allow_search_by_phone',
  'allow_search_by_username', 'allow_search_by_email', 'allow_search_by_qrcode',
  'allow_view_by_non_friend', 'allow_receive_message_from_non_friend'
]) AS fields(key)
WHERE jsonb_typeof(privacy_settings -> key) = 'null';
```

### Remote privacy settings in plan mode

Upgrade all Logic seeds before enabling this Msg build with
`PRIVCHAT_REMOTE_MODERATION=plan`. The planner needs SELECT on
`privchat_users.user_id` and `privchat_users.privacy_settings` on the primary.
A live Msg lease is required. Gate credentials cannot read privacy settings.
The existing msgtrans moderation request uses operation 21 and a positive
signed 64-bit user ID in network byte order after the grant. The success
reply contains byte 1, the same eight-byte user ID and one flag byte.
Bits 0 through 7 represent group adds, card adds, phone search, username
search, email search, QR search, non-friend profile visibility and
non-friend messages. The trace stays in metadata. No setting JSON or
account identifiers other than the subject travel in the reply.

A missing remote user, invalid settings, failed lease check or malformed
reply fails the read. Msg does not consult its local pool on this path.
Search uses one read for visibility and non-friend messaging. Profile
detail uses one block lookup for adding friends and messaging. A block
in either direction disables messaging even for friends. Privacy read
failures no longer yield permissive defaults in these RPCs.

The directory preflight verifies a live setting change, a null boolean,
a missing subject, recovery after repair, Gate rejection and an inactive
Msg view. Monolith and embedded configurations retain local reads. Account
updates and the ordered send recheck still use the coordinator transaction.

### Remote privacy update planning for regional Msg

In regional plan mode, Msg holds the account ordering guard from the
projection barrier through projected submission. Logic reads the current
account version on the same PostgreSQL primary as the projector, merges
the JSONB patch and allocates a new version. The planner needs SELECT
on user_id, privacy_settings and sync_version, EXECUTE on public.now_millis
and USAGE on public.privchat_user_entity_sync_version_seq. The planner
never updates the user row. A lost plan can consume a sequence number.
All account writers must observe the regional ordering guard. Direct
administrative changes to account rows during service can invalidate a
committed predecessor and stop projection.

Operation 22 uses the authenticated msgtrans moderation link. After the
grant, the request carries a positive i64 subject and two bytes using
the operation 21 bit order. The mask selects fields and the values byte
sets them. Bits outside the mask must be zero. The reply echoes the
subject and both bytes after a status byte. Status 2 means missing user
and ends the frame. Status 1 adds the old version, new version and
timestamp (three big-endian i64s), then the merged settings object in
UTF-8 JSON. The complete reply is bounded to 64 KiB. Unknown settings
survive the merge. Msg validates the echo, requested fields and version
progression and constructs only the three permitted account columns.
The existing Raft account image and idempotent projection format are
unchanged. No local retry or direct SQL fallback follows planner failure.
Standalone updates retain their embedded transaction.

Upgrade the Logic seeds first. Use the matching SDK accounts example
for the remote crash tests. After Logic replacement, the fixture checks
a fresh planner SQL statement, the SDK subject and the privacy delta in
applied WAL entries on distinct voters. After Msg recovery the SDK reads
the setting again and the fixture checks PostgreSQL independently.
The promotion variant also replaces the PostgreSQL primary.

### Regional channel visibility and projected PTS

With `PRIVCHAT_REMOTE_MODERATION=plan`, upgrade all Logic replicas before Msg.
Regional difference and batch head requests use moderation operation 23 over
the existing mTLS msgtrans connection. Logic requires a live Msg grant and
runs one SELECT per page on its planner pool. Embedded mode calls the same
Logic query in process. This moves the visibility and head lookup only.
Msg still owns the quorum barrier, pending journal merge and response.

Msg keeps the membership read guard across the lookup and merge. It sorts
and deduplicates positive channel IDs, sends at most 2,048 per page and
reconstructs results in client order. Pages can observe different projection
positions. Each reply binds the user and every requested ID in order.
Missing and hidden channels both encode as -1. Zero denotes a visible
empty channel. A pending entry cannot grant access. The trace stays in
metadata. A failed transport may retry once with multiple seeds within
the same 500 ms page deadline and lease. Refusal, invalid reply or exhausted
deadline fails the operation without returning partial results or falling
back to SQL on Msg.

Local verification used a private PostgreSQL instance and the mTLS directory
fixture for member, missing channel, outsider, wrong role and inactive lease
checks. A separate two-group crash drill with development Msg and Logic and
previously built Gate, File and SDK clients passed Logic replacement and
PostgreSQL promotion. Lost-ACK replay returned the same ID with one commit.
Read reconciliation took 20.676 s and all three voters agreed through
[34, 14]. This mixed build does not qualify release capacity or 24-hour soak.

The Phase 3 remote-projection and remote-pg gates now require a fresh
Logic planner visibility SELECT between coordinator readiness and the SDK
cross-Gate difference confirmation. The audit rejects earlier statements,
wrong session names, missing membership predicates and missing or repeated
evidence. PostgreSQL parameter logging stays disabled, so the SQL evidence
identifies the query path while the SDK checks the actual message and PTS.
On the same local mixed build, recovery took 21.588 s without primary
promotion and 28.622 s with promotion. Both runs committed the retry once
and matched all three voters through [34, 14].

### Projected submit receipts

Upgrade Logic before Msg when using `PRIVCHAT_REMOTE_MODERATION=plan`.
Operation 24 uses the primary planner pool to check a regional submit's
device claim and its message, including the timestamp from the commit
when retained. The planner needs SELECT on `privchat_client_msg_registry`,
`privchat_messages` and `privchat_commit_log`. The request and response bind
sender, exact device string and unsigned local ID. Trace context stays in
msgtrans metadata. A failed transport may retry once with multiple seeds
under the original lease and deadline. A negative reply cannot be retried
as a miss. Configured remote reads never fall back to Msg SQL.

Only an absent registry key is a miss. Logic rejects missing, inconsistent
or ambiguous timeline matches. On a hit Msg takes the ordering guard,
crosses a new projection barrier, checks the session and compares a second
receipt before returning the original response. A changed receipt fails
closed. The post-apply ambiguity check also uses this lookup and requires
a live accepted message. Embedded regional mode calls the same Logic query.
Standalone retains its existing retention rules. Both the regional RPC preflight
and the ambiguous receipt check use the Logic lookup.

The recovery audit checks for two planner claim statements bracketing
the device fence after handoff, before accepting the cross-Gate replay.
Parameter logging remains disabled. The SDK checks the replay key, ID and
PTS separately. The mTLS fixture exercises a missing key, wrong device,
unsigned maximum local ID, conflicting local ID, duplicate message rows,
a Gate caller and a disabled lease.

Local recovery with development Msg and Logic and previously built Gate,
File and SDK clients passed both checks. With PostgreSQL promotion the
SDK reconciled in 18.648 s and all three voters matched through [34, 14].
With the original primary it reconciled in 27.421 s through [34, 15].
Both recovered the original ID with a single commit. These functional runs
do not establish latency improvements, release capacity or soak stability.


### Authenticated replay inside the channel lock

Regional sync and wire sends return a typed device receipt on a registry
hit. This keeps the original server ID and PTS without transferring the
message body back from Logic or creating a new history or delivery entry.
Msg checks the session and the target timeline before returning a replay.
The optional channel batch path probes the same registry and falls back to
serial processing on a hit. Wire clients with pre-Raft keys use the Logic lookup described below. Internal callers without an authenticated
device that request a full message retain their existing API.

For an ordinary keyed sync submit, a negative primary lookup can cover the
second lookup only inside the same task-local RPC. The ingress quorum view
must already be fully projected when the miss is recorded. Under ORDER,
channel and claim locks, Msg consumes the view once, checks the original
100 ms age limit and validates the write generation for the channel and
sender. Channel, sender, device and unsigned local ID must all match.
Any change, pending suffix, catch-up view, attachment or batch disables
this shortcut. A failed lookup never authorizes a new proposal. This does
not skip the device or send policy checks.

The private PostgreSQL series test replays a committed prefix, rejects an
incorrect channel type, mismatched device and stale session, and verifies
the durable row counts after retrying the suffix.

Four local mixed-build diagnostics ran in the order below. Gate, File and
the SDK client were reused. Msg and Logic were development builds. Each
run exercised four groups, a stalled receiver and 400 sends with remote
projection. All four verified 400 durable messages, PTS and dispatch rows.

| Msg build | Unaffected senders within 12 s | P99 incl. head read (ms) | Voter mean flush range (ms) |
| --- | --- | --- | --- |
| Locked receipt path | 0/3 | 868.546 | 14.824–15.629 |
| 84c3819 | 3/3 | 814.179 | 13.665–14.419 |
| 84c3819 | 0/3 | 1153.322 | 18.087–19.320 |
| Locked receipt path | 3/3 | 361.372 | 13.188–14.230 |

Both variants failed one run. The variation does not support a throughput
or latency improvement claim. Release qualification and 24-hour runs
remain separate.

Two-group lost-ACK recovery with the locked receipt path passed after
Logic replacement and coordinator SIGKILL. The SDK reconciled in 15.036 s
with PostgreSQL promotion and 27.293 s with the original primary. Both
checks confirmed a single commit, the original ID, planner reads across
the session fence and identical voter prefixes through [34, 14].


### Wire retries with pre-Raft keys

Upgrade all Logic seeds before enabling the updated Msg voters. In
`PRIVCHAT_REMOTE_MODERATION=plan` mode the Logic planner principal
(`PRIVCHAT_MODERATION_PLAN_DATABASE_URL`) needs SELECT on
`privchat_message_dedup(dedup_key, message_id)` and
`privchat_messages(message_id, channel_id, sender_id, local_message_id, pts)`
in addition to the registry read permissions. Logic checks those grants on
planner startup. The basic moderation reader keeps its existing permissions.
Roll back Msg before Logic. An unsupported request or unavailable planner
fails the lookup. Msg cannot interpret the failure as an unused key.

For an authenticated SendMessage with a nonzero local ID, operation 25
checks the registry first and consults the old wire key only on a miss.
The legacy reply carries the original channel, message ID and PTS, bound to
the sender, device and local ID. Missing historical PTS retains the old
zero ACK. A dangling key, ambiguous message ID, wrong sender or conflicting
stored local ID fails the request. Msg validates the session under the
ordering guard and checks the same receipt again before acknowledging a
replay. The embedded regional path uses the same Logic function. Ordinary
standalone writes keep their existing transactional lookup. Sync uses the
registry-only operation 24 and does not inherit wire fallback semantics.

The local directory-link suite passed 28 tests. The separate
`remote_moderation_checks_claim_role_and_lease` run against disposable
PostgreSQL and a Logic process covered old keys with missing local IDs,
wrong owners, mismatched local IDs, dangling and duplicate messages,
registry precedence, a Gate caller and a revoked lease. Msg passed 117
tests with 5 fixture-specific tests skipped. This run did not exercise a
client upgrade against a live pre-Raft deployment.

### Login audit planning

With regional planning enabled, the coordinator holds the login audit
mutex and shared business guard across the barrier, Logic preview and
projected submission. Operation 26 uses the existing authenticated Msg
link, lease and trace metadata. It carries a token identifier, never the
bearer token. Requests and replies are bounded at 64 KiB. Variable JSON
fields are length-delimited in the binary RPC. Their representation in
the existing JSON projection and Raft log stays unchanged.

Logic checks for a matching token and device, computes first use and
tests the insert or notification update in a transaction that it rolls
back. An existing matching receipt skips submission. Conflicting receipts
are refused. Only the committed projection publishes changes. PostgreSQL
sequences can advance during preview. See the [regional runbook](../docs/REGIONAL_RAFT.md#登录审计)
for rollout order and required planner grants.

Local verification used development Msg and Logic plus the existing
Gate, File and SDK binaries from phase3-20261230212138. The two-group
lost-ACK test checked the planner statements after Logic replacement and
compared existing login records after SIGKILL, excluding the mutable
notification columns. SDK recovery took 17.712 s with PostgreSQL promotion
and 17.937 s with the same primary. Both retained the original message ID
and one commit, with identical voter prefixes through [34, 14]. These
success-path binaries preceded the explicit short-refusal check. The
updated directory integration test covers that refusal, missing device
FK, retry, device conflict, refresh and duplicate notification behavior.
The binary/JSON compatibility test passed, Msg passed 118 tests with five
fixture-specific skips, and 110 acceptance script tests passed. This
diagnostic does not establish release capacity or 24-hour stability.

### Login history through Logic

The two service-key-protected login log GET routes share Logic's history
reader. With regional planning enabled, authenticated Msg peers use
operation 27 with the normal lease check and msgtrans trace metadata.
Deploy Logic first. The audit planner already needs SELECT on the audit
table. A page request is capped at 100 summaries. The binary request
limit is 1 KiB and the reply limit is 256 KiB. An oversized detail record
or an unavailable planner fails the lookup. A successful missing-record
response is distinct from a refused read.

The count and page use the same read-only repeatable-read transaction.
SQL filters are parameterized and the page sorts by creation time and
log ID, both descending. The receiver checks the echoed filter, total,
page size, ordering and detail identity. Separate pages can still reflect
new commits. Only the detail route requests the token identifier and
variable JSON fields. The repository's full-row helpers remain available
for embedded callers.

The isolated directory integration test compared local and remote pages
with tied timestamps and verified the empty page, detail identity, bind
filters, Gate refusal and lease expiry. All three focused login tests
passed. Msg passed 118 tests with five fixture-specific skips. The
acceptance script suite passed 111 tests.

The two-group lost-ACK exercise used development Msg and Logic with Gate,
File and SDK from phase3-20261230212138. It checked HTTP authentication,
summary fields, detail, missing records, page validation and planner SQL
after Logic replacement and again after coordinator loss. Recovery took
18.976 s with PostgreSQL promotion and 16.840 s with the same primary.
Both runs verified the original log records, one message commit and
voter prefixes [34, 14]. These are local functional checks.

### Standalone login audit concurrency

The monolith and default single Msg use the embedded Logic login service. On a
positive cache hit the token, user and device must all match. On a miss,
the connection handler waits for the PostgreSQL transaction before deciding
whether to send a new-device notice. As before, an audit error on this path
is logged and suppresses the notice without revoking the authenticated session.

Logic takes transaction-scoped locks in token then device order and reads
history in a subsequent READ COMMITTED statement. Concurrent retries of one
token return the original record. Concurrent tokens on one device can create
two records but only the first is marked new. The lock hashes only serialize
work. The database lookup checks the actual identities. This requires every
writer to use the updated path. It does not repair historical duplicates.
Notification retries must match the stored method and timestamp.

The PostgreSQL test in `remote_moderation_checks_claim_role_and_lease` also
exercises these embedded operations against a separate device. This does
not move single Msg audit traffic to a separate process. Regional creation
continues to use the Raft barrier and the existing projection contract.

### Standalone administrative history via registered Logic

On single Msg, enable `PRIVCHAT_REMOTE_LOGIN_HISTORY=1` only after deploying
all Logic seeds with `--reads`, `PRIVCHAT_MODERATION_DATABASE_URL` and
`PRIVCHAT_LOGIN_HISTORY_DATABASE_URL`. Use the same primary and database for
both pools. The latter takes up to four connections, sets read-only transactions
by default and needs SELECT on `privchat_login_logs`. Keep the publication
variables when serving File. Do not combine the history URL with the regional
planner URL. The planner already provides these reads on regional deployments.

The service-key check stays at the admin API. Msg sends operation 27 over
msgtrans under its current registration. The history view does not enable
message planning, login writes or projection. The 500 ms RPC budget applies.
There is no local SQL fallback. To roll back, disable the Msg switch first.
The standalone release check verifies list, count and detail queries in the
Logic database session, revokes its SELECT privilege, checks both endpoints
fail, then restores access and rechecks the responses.

### Standalone login writes through Logic

Enable the standalone history settings above first. Set
`PRIVCHAT_LOGIN_WRITE_DATABASE_URL` on every Logic seed, then set
`PRIVCHAT_REMOTE_LOGIN_WRITE=1` on the registered single Msg. The writer
uses up to eight connections to the same primary database as the directory
and Msg. Provision a dedicated role. The following grants assume the default
schema and existing CONNECT and schema USAGE privileges.

```sql
GRANT SELECT, INSERT, UPDATE(notification_sent,notification_method,notification_sent_at)
    ON privchat_login_logs TO login_writer;
GRANT USAGE ON SEQUENCE privchat_login_logs_log_id_seq TO login_writer;
GRANT SELECT, INSERT, UPDATE, DELETE ON privchat_login_notices TO login_writer;
GRANT SELECT ON privchat_service_directory, privchat_service_slots,
    privchat_service_registrations TO login_writer;
GRANT UPDATE(revision) ON privchat_service_directory TO login_writer;
GRANT UPDATE(ready) ON privchat_service_slots TO login_writer;
```

The last two grants permit row locking and also permit changing those two
columns. Restrict this credential to Logic. The write handler only locks the
directory rows. Operation 28 uses the authenticated Msg grant and the same
bounded login codec as operation 26. Only 28 commits a standalone change.
Operation 26 still rolls back its preview. A response is encoded before
commit and sent after commit. Reusing the token returns the same row without creating a second
notice. The RPC is not automatically retried.

The writer verifies a boot-specific marker and the exclusive application
lock on the same database session. It rejects all four regional metadata
tables. It holds a shared transaction lock through commit, rechecks the
directory epoch, generation, lease and boot under row locks and verifies
writer ownership again. A replacement server takes the exclusive drain
lock before startup. Upgrade every possible replacement before enabling
this path. Stop the single Msg and drain writes before changing deployment
mode. PostgreSQL HA still requires fencing the old primary.

Run the following test against a **fresh disposable database** specified
by `PRIVCHAT_TEST_DIRECTORY_URL`. It creates and drops test metadata tables.

```sh
cargo test --locked -p privchat-logic --features directory-link --lib standalone_writer_fences -- --ignored
```

The local two-Gate, one-Msg, one-Logic, two-File check used the updated
development Msg and Logic with existing release Gate, File and SDK binaries.
A PostgreSQL trigger rejected inserts from any role other than the Logic
writer. The ten SDK phases, token uniqueness check, history permission
revocation and restoration, and upload resume passed. The separate
`standalone_writer_fences` and dual-Logic registration tests passed on fresh
databases. This is mixed-build integration evidence only.

### Recovery of remote standalone login notices

Apply migration 017 with the new Logic binary and grant the outbox privileges
above before upgrading all Logic seeds and then Msg. This applies to registered
standalone remote writers with system messages enabled. Regional audit previews
reject queue operations. Embedded writers retain the existing dispatch path.

For a new device and a token at most 120 seconds old, Msg requests a queued
login. Logic inserts the audit and queue key together. There is no historical
backfill. An eligible committed login survives a missing RPC response. Msg
claims at most 16 rows at a time and uses the persisted protocol device type
for the label. Only the log ID and retry time are stored in the queue. A claim
expires after 30 seconds. Msg uses the durable message key
`service-notice:login:<log_id>` on every attempt. Logic commits the system
message timestamp and queue deletion together. A receipt means the server
message exists, not that a client has seen it.

Monitor queue size and the oldest due time. If a writer is unavailable or a
send fails, restore service and allow claims to expire. Stop new logins and
drain the queue before switching to embedded logic, disabling system messages
or enabling regional Raft. Do not carry pending claims across a change of writer mode.

Migration 017 also corrects the volatility of `public.now_millis()`. The
wrapper reads PostgreSQL transaction time. With the old IMMUTABLE declaration,
a prepared query could keep the first execution's timestamp indefinitely,
including in the queue eligibility predicate. STABLE preserves a single
transaction time while allowing later transactions to advance. The migration
role must own this function. This correction affects all consumers of the
wrapper and does not rewrite previously stored timestamps.

Two local standalone runs on separate fresh databases passed the prepared
clock check and ten SDK phases with two Gate and two File processes. Both
rejected the first notice receipt using a PostgreSQL trigger. The fixture
made that claim immediately due, checked that the original message ID
survived, and required an empty queue. These runs used development builds
of Logic and Msg with existing release Gate, File and SDK binaries. They
do not measure the natural 30-second retry delay or establish soak capacity.

The current standalone release check supersedes the accelerated retry.
It never changes a claim deadline. A fixture trigger rejects the first two
receipts for one log ID. After the first rejection it kills Msg and requires
a replacement with a newer registration generation. After the second it
keeps the replacement running. The audit requires three committed claims,
exactly 30 seconds of lease time each, no early claims, a drained queue,
the original deduplication mapping and only one matching physical message.

A local run using development Msg and Logic plus existing release Gate,
File and SDK binaries measured 37,215 ms between the first two claims
(including restart) and 30,180 ms between the last two. Both intervals
include scheduling and polling. They are not message delivery latencies.

### Regional login reminder replay

After migration 017 and a uniform voter upgrade, enable
`PRIVCHAT_RAFT_LOGIN_NOTICES=1` on all voters to record reminder intent
in new eligible login events. Legacy events keep their original semantics.
The projector inserts the pending row on first application. The remote
planner claims work via operation 29 under a live Msg lease. Projection
of the receipt marks the audit and deletes the pending row atomically.
Replaying the original event after delivery must leave the queue empty.

Two local two-group crash runs using development Msg and Logic and existing
release Gate, File and SDK binaries held a pending reminder across coordinator
and Logic failure. Recovery took 17.098 seconds with the same primary and
17.462 seconds with PostgreSQL promotion. Both runs verified the recovered
message ID, one commit, reconciled reads and matching voter prefixes through
[34, 15]. The fixture released the reminder after recovery and verified its
message, receipt and drained queue. These timings cover message recovery,
not the reminder retry interval or sustained capacity.

### Difference read isolation and failure evidence

The direct soak of 9cd3e7c stopped in batch 22 with SDK code 3 and
`difference view unavailable`. Its last log did not distinguish the
regional view from remote authorization. The routed run is independent.
Do not count either preflight success or a partial soak as a 24-hour pass.

Msg now keeps a separate lazy msgtrans connection for visible heads.
Reconnecting a planning or receipt RPC cannot evict that connection.
The 32-call admission limit, 500 ms page budget, lease checks and maximum
of one transport retry across seeds still apply. This isolation does not
establish the cause of the original failure.

With `PRIVCHAT_LOOKUP_FAILURES=1`, the capacity failure summary separately
counts failed transport attempts for heads and failed difference requests.
The latter distinguish subject conversion, single-channel tail, batch view,
remote heads and embedded SQL. A failed attempt can precede a successful
retry. Counts cover only complete matching lines in the final MiB per log.
They contain no request parameters or raw transport errors.

### Logic seed connection isolation

Within each Msg lookup class (delivery, visible heads, other calls), each
configured Logic seed now has its own lazy connection and handshake lock.
A stalled first handshake cannot hold the second seed's lock. The preferred
seed changes on transport failure. Calls already in flight retain their own
sequence of seed indices so a concurrent rotation cannot send a retry to
the original address. An exhausted or refused request never authorizes a
local SQL fallback.

Only snapshots, visible heads and receipt lookups may retry once under the
same Msg grant and 500 ms absolute deadline. A valid negative reply is final.
A connection can be retained per seed per class, up to three per configured
seed for these lookups, in addition to registration and other traffic.
The shared 32-call admission limit is unchanged.

A warm lookup clones the cached client without joining the TLS handshake
queue. Concurrent cold callers share one handshake per seed and check
their lease and deadline again after acquiring its lock. Dropping a pending
handshake leaves the slot available. A failed RPC can evict and rotate only
the exact client it used. A late failure from an earlier connection leaves
the replacement and its seed preference intact.

### PostgreSQL role checks after reconnect

The standalone Logic binary checks every new physical connection in its
service pools, including replacements after failover. All endpoints must
target the same authoritative PostgreSQL primary. A physical standby is
rejected even when it could serve the query. The connection checks verify recovery state and transaction mode. Before
opening its listeners, each Logic process also checks that the application
pools share one physical PostgreSQL database.

| Pool | Transaction mode | Connection limit |
| --- | --- | ---: |
| Service directory | Writable | 8 |
| Publication verification | Read-only | 4 |
| Publication grants and claims | Writable | 4 |
| Moderation and approval queries | Read-only | 8 |
| Login history | Read-only | 4 |
| Administrative reads | Read-only | 4 |
| Standalone login writes | Writable | 8 |
| Regional planning | Writable | 4 |
| Regional projection | Writable | 17 |

Only enabled pools consume connections. The checks apply to the dedicated
service constructors. Code injecting an existing pool via `Directory::open`
must enforce its own endpoint policy.
Pool acquisition is bounded at three seconds. Shorter RPC deadlines still
apply. This checks a new connection only. Operators must still fence the
old primary and terminate its sessions during a promotion.

Run `python3 scripts/test_logic_primary.py` with PostgreSQL tools and Cargo
on PATH. The isolated test starts a local primary and a streaming replica
on private Unix sockets. It redirects a one-connection pool after the first
connection closes, checks that the replica is independently reachable but
rejected by the pool, then switches back and verifies the transaction mode
on the replacement session. It exercises both read and write pools and
checks that a read-only primary session cannot start the remote projector.


### Database identity at Logic startup

The Logic listener takes a random transaction-scoped advisory lock in one
application pool and verifies the lock key, backend PID and database OID
from every other application pool. This catches different writable databases
on the same PostgreSQL instance as well as unrelated servers. Role names
and connection strings can differ. No table is modified by the check.
The lock is released on rollback or disconnect. A mismatch or missing lock
visibility prevents listener startup. Allow the application roles to query
`pg_catalog.pg_locks` and `pg_catalog.pg_database` and the anchor role to
call `pg_try_advisory_xact_lock(bigint)`.

The service directory may use a separate database unless standalone login
writes are enabled. Those writes check the directory lease in the same
transaction. This cross-pool check runs once at startup.

Each dedicated Logic pool also pins the non-secret UUID from
[migration 018](../crates/privchat-logic/migrations/README.md#database-identity-for-logic-pools)
on its first valid physical connection. A replacement connection must
present that UUID and pass the primary and transaction mode checks. The
identity lookup shares the existing connection check query. It adds no
per-request SQL. An independently initialized database will be rejected
even when it has the same name and schema. Restored copies and physical
replicas share the UUID. Neither check detects a fork of the same database
or a process started entirely against the wrong database. Keep primary
routing and old-primary fencing in place during failover.

The isolated reconnect test also migrates two disposable databases on the
same primary. It accepts a separate directory for publication and Raft,
rejects a misrouted projector or standalone login writer, and verifies that
the advisory lock is released after rejection.

### Application and local projector reconnect checks (2026-12-31)

Logic opens the application pool and checks the ordinary-mode Raft metadata
guard before repository startup. The local projector receives an opaque
source derived from that pool, retaining a separate connection budget of
one per group plus one. It checks the same database identity and writer
witness on new connections. The remote projector retains its own writer
registration. Msg still opens an application pool and needs database access.

`python3 scripts/test_logic_primary.py` exercised the new path with physical
replication, a second writable database with a copied UUID and a different
writer, and a replacement writer on the original database. Replacement
connections rejected all three mismatches. Restoring routing and identity
allowed the original pool to reconnect while its writer still held the locks.
The test also checked disabled and configured statement timeouts.
`bash scripts/raft-marker-recovery.sh` passed all four recovery checks.

Local development binaries, SDK fixture 3bf5488 from phase3-20261230212138,
two groups and three voters. The first embedded crash run replayed unread
state but timed out after 80 seconds waiting for the SDK sender. Its cause
is unresolved. A repeat verified cross-Gate message ID and PTS, one commit,
read convergence in 19.505 seconds and equal applied prefixes [31, 15].
The remote Logic and PostgreSQL promotion run reconciled in 20.538 seconds
with prefixes [37, 15]. The crash harness now reports fixed progress labels
on timeout and checks the cross-Gate receipt for both projection modes.

Each local group run checked 200 messages and 1,600 receiver rows.
Initial monolith and two-Gate P99 were 200.070 and 2,932.215 ms respectively.
The latter exceeded the limit during a concurrent build. Repeating both
after compilation with unchanged thresholds produced 577.777 and 232.565 ms.
These small samples do not establish the cause of the outlier, production
capacity or a 24-hour pass.

With the same development builds, two Gates, one Msg, one Logic and two
File workers passed ten SDK phases, including the remote administrative
permission checks and the SDK resumable upload. The fixture verified four
publications and three claims.

### Direct repair regression (2026-12-31)

The regional PostgreSQL test concurrently reopened a one-sided Direct in
both directions. It recorded one repair, replayed it twice on a second
database, compared the restored version and timestamp, preserved the other
user's flags and unread count, and refused replay against a different pair.
The mTLS planner test removed both views and proved preview rollback.

The two-group crash fixture removed one side after coordinator replacement.
It required the original channel ID, two projected rows and one identical
applied RepairDirect entry per voter. Local runs with development Msg and
Logic and frozen Gate, File and SDK binaries from phase3-20261230212138
passed both with PostgreSQL promotion (26.872 s) and without (27.543 s).
Both runs ended at matching applied prefixes [39, 15]. These runs covered functional
fault checks only.

### User channel preferences (2026-12-31)

Pin, mute and hide use one Logic write path. The regional coordinator
holds the write barrier through planning and projection. A remote planner
reserves a version only for an effective change. Standalone writes use
the application pool in a Logic transaction. See the coordinated upgrade
instructions in [Regional Raft](../docs/REGIONAL_RAFT.md).

On isolated PostgreSQL databases, the regional Direct test rejected a
nonparticipant and a forced projection failure without publishing a
positive cache entry. Four effective changes produced four records despite
a repeated pin. Replaying each twice preserved the peer view, field values,
timestamp and version. A fresh service read the hidden and subsequently
visible channel from the restored database. Reapplying a superseded pin
failed. A standalone unmute retained the existing eight unread messages,
pin and hidden state. The assistant regression also passed.

The internal suite passed 33 tests, the Logic channel filter passed five
and the four explicit directory integration tests passed. They exercised
the planner over mTLS, including a no-op after projection. The regional
test used a recording authority. This does not measure live quorum latency
or prove failover during a preference change.

The two-group remote projection regression with development Msg and Logic
and frozen Gate, File and SDK fixtures passed. After ACK loss, SIGKILL,
Logic failover and PostgreSQL promotion, readback reconciled in 19.731 s
with one commit and the original ID. All three voters agreed through
[39, 15]. This run did not inject a concurrent preference change.

### Preference handoff regression (2026-12-31)

The native probe issued six successful RPCs through Gate. The trace
required exactly six planner reads and three projector writes. The first
run exposed missing statement logging on the projector connection. The
crash fixture now enables it with bind values suppressed. No production
logging settings changed.

Development Msg, Logic and probe binaries with frozen Gate, File and SDK
fixtures passed both two-group scenarios. Message reconciliation took
17.689 seconds with PostgreSQL promotion and 17.498 seconds without it.
Applied prefixes matched across all three voters through [50, 15] and
[45, 20] respectively. In each case the pre-crash and post-recovery
preference records matched, including the projected timestamp and version.
The probe completes its writes before coordinator failure. This does not
cover a preference RPC in flight during failure or a 24-hour soak.

### Entity synchronization through Logic (2026-12-31)

Channel, group and group-member pages use the same Logic queries in
embedded and remote planner deployments. The regional read barrier runs
before querying. Only a configured remote planner sends operation 34.
The standalone administrative reader does not implicitly gain planner
permissions. The client RPC and cursor formats are unchanged.

All 33 internal tests, seven selected Logic channel tests, four directory
integration tests, three regional PostgreSQL tests and 59 Python checks
passed. The directory tests compared embedded and remote pages, denied a
nonparticipant and a departed participant, and read a two-member group
one row at a time. Cold replay returned a hidden Direct with the committed
flags and an empty delta at the returned version.

The Gate probe verified full and incremental channel sync through the
remote Logic planner before coordinator failure. The post-failure checks
compare the preference projection and applied WAL entries. They do not
repeat the original probe's RPC on a reauthenticated connection.
With development Msg, Logic and probe binaries and frozen Gate, File and
SDK fixtures, message reconciliation took 27.746 seconds with PostgreSQL
promotion and 18.580 seconds without promotion. All three voters matched
through [50, 15] and [45, 20] respectively. Neither run measures capacity.

### Independent Logic for single-Msg channel operations (2026-12-31)

The standalone directory test now enables the channel pool documented
in [Gate and Msg](../docs/GATE_MSG.md). Operation 34 serves channel,
group and group-member sync. Operation 35 commits a user preference using
the same transaction fencing as the standalone login writer. The two
pools and switches are independent. Neither grants regional planning.
The single-Msg process still owns its writer lock and uses PostgreSQL for
other paths, including Direct creation.

With development Msg, Logic and native probe builds, two frozen Gate and
two File workers and the SDK fixture passed all ten phases. The probe
verified full and incremental channel sync via the dedicated pool. Six
preference RPCs produced exactly three updates attributed to channel_writer.
Revoking UPDATE on is_pinned produced an RPC error and left a new user's
preference row unchanged. The fixture restored the grant. The standalone
audit requires this checkpoint. Login retries occurred after 37538 and
30187 ms. Upload verification counted four publications and three claims.

The 48 selected Rust tests included the disposable PostgreSQL writer
fence test. Missing writer markers, each of four Raft metadata tables,
a nonparticipant and a drained lease blocked writes. A repeated pin
preserved the original row version. All 83 selected Python checks passed.

The two-group regional regression with Logic replacement and PostgreSQL
promotion converged in 19.051 seconds with matching applied prefixes
[50, 15] on three voters. It used the regional planner and projector
without the standalone channel pool. These were functional checks only.

### Standalone Direct creation and repair (2026-12-31)

Operation 36 extends the standalone channel pool to open ordinary Direct
channels. It uses the same pair lock as the old repository and the same
creation and repair plans as the regional path. Both embedded and remote
standalone calls now hydrate the cache from the committed row. The separate
private-assistant provisioning path remains unchanged. Deploy the expanded
[role grants](../docs/GATE_MSG.md) and upgrade Logic before enabling the
new Msg path. A failed remote call never falls back to a local insert.

The disposable PostgreSQL test rejected the second user view, verified
rollback, raced two opens and saw one creation and one reuse. Repair
preserved the original ID, pin and nine unread messages. Missing writer
markers, Raft metadata and a drained grant all rejected the standalone
operation. The selected Rust suites passed 48 tests and the three Python
audit and fixture suites passed 65.

The two-Gate single-Msg directory scenario passed ten SDK phases. Its
native probe opened each Direct twice. Database triggers required one
channel, two participants and two user views in a single transaction
under channel_writer. The fixture also verified the permission revocation
case, four File publications and three claims. It used development builds
of Msg, Logic and the probe with frozen Gate, File and SDK fixtures.

The two-group remote projection regression with PostgreSQL promotion
and Logic replacement reconciled in 27.711 seconds. All voters agreed
through [50, 15]. This was a functional test, not the 24-hour gate.

## Standalone channel membership and snapshots

With PRIVCHAT_REMOTE_CHANNELS enabled, a single Msg uses Logic's channel
index and snapshot operations for channel lists and point reads. A cached
Direct no longer short-circuits membership discovery during related-user
sync. Each page holds at most 256 IDs and flags, with four concurrent
snapshot requests per list. A snapshot uses one repeatable-read transaction.
The list as a whole can span changes in membership.

In the two-Gate standalone fixture a native client opened a Direct twice,
pinned, muted and hid it, then verified that related-user sync included
the peer. PostgreSQL logs required both index and snapshot queries on the
Logic channel connection. All ten SDK phases passed with two File workers.
Msg, Logic and the probe used development builds with frozen Gate, File
and SDK fixtures. The selected Rust suites passed 48 tests and six Python
suites passed 83. This fixture does not measure large-list latency.

The two-group regression replaced Logic and promoted PostgreSQL. After
a lost acknowledgement and forced termination, retry recovered the same
ID with one commit. Reads reconciled in 27.67 seconds and all three
voters agreed through [50, 15]. The 24-hour gate remains separate.

## Explicit Direct visibility

The ordinary Direct RPC now restores only the caller's existing view
through the preference writer. This follows creation or repair in a
separate operation. If the visibility write fails, the RPC reports an
error and retry reuses the pair. Background provisioning and repair
preserve visibility even when Msg remembers the hidden flag.

The two-Gate single-Msg fixture seeded hidden views in PostgreSQL without
populating the Msg cache. The native probe reopened, pinned, muted, hid,
reopened twice and hid again. The fixture checked the six effective
transitions under channel_writer, including the initial restore. The peer
stayed hidden. Revoking the hidden column's update grant made the RPC fail
and left both views hidden. This simulates cold state without restarting
Msg during the RPC. All ten SDK phases passed with two File workers.
The selected Rust suites passed 48 tests and six Python suites passed 83.

With two Raft groups, a visible retry produced no event. Each voter's
WAL contained exactly pin, mute, hide, show and hide for the probe pair.
After PostgreSQL promotion and Logic replacement, the projected flags,
timestamp and version matched the WAL. Reads reconciled in 27.367 seconds
and all three voters agreed through [52, 15]. This development build
used frozen Gate, File and SDK fixtures. It does not cover failure between
the two Direct RPC steps or replace the release soak.

## Private File downloads

A Unix File with independent completion can serve its own encrypted
objects. See [deployment and rollback](../docs/GATE_MSG.md) for the
optional download key and remote read source configuration. External
origins remain the default. S3 continues to use its own signature format.

After Logic authorizes the record, the issuer sends the object key and
source scope over the existing authenticated msgtrans File read link.
Only the endpoint assigned to that volume may sign. The issuer checks
the exact HTTPS base, object and expiry before returning the URL. An
enabled signer failure cannot fall back to an unsigned URL. File checks
the ticket at request start. A previously issued bearer remains usable
until expiry or key replacement. Download streams retain their own
concurrency permit until closed and serve one byte range per request.

The standalone audit requires three distinct signed object downloads
across two owners. The native issuer checked full and partial ciphertext
against the original buffers and rejected unsigned URLs, tickets sent to
the wrong node and invalid ranges. Ten SDK phases passed. This run used
development Msg, Logic, File and issuer binaries with frozen Gate and SDK
fixtures. It used loopback HTTP for the data path. The selected Rust
suites passed 52 tests and the Python suites passed 84.

The two-group crash fixture repeated the signed downloads with PostgreSQL
promotion and Logic replacement. A lost acknowledgement and forced exit
produced one message commit and the same ID on retry. Reads reconciled in
21.992 seconds and all three voters agreed through [52, 15]. This is a
functional regression, not the release soak.

## Remote burst regression on fcb3891

The local frozen run phase3-20261231030812 failed the release gate.
In the second four-group round, the three unaffected senders took
13.400, 13.737 and 13.259 seconds for 100 sequential operations each.
None met the 12-second ACK deadline, although aggregate P99 was
507.494 ms against the 1000 ms limit. All 400 writes were durable and
the voters agreed through [165, 238, 224, 226]. The other five rounds
passed. The runner stopped before the 24-hour stage.

Worker 1 spent 4.471 seconds querying PTS and 8.929 seconds submitting.
The first voter's four WAL sync means ranged from 20.513 to 24.513 ms.
These concurrent measurements do not isolate a cause. Keep the quorum
reads, durability requirements and both performance thresholds in place
when comparing future runs.

## HTTPS download acceptance

The private File fixture now runs two loopback TLS listeners with separate
DNS identities. Before reporting readiness each listener checks its own
certificate against the fixture CA and confirms a wrong hostname fails.
The issuer trusts only that CA, maps the reserved names to loopback,
disables redirects and preserves the signed path and query. The proxy
forwards only GET and HEAD under /files/ to the assigned worker and
suppresses request logging. The release manifest includes the proxy code.

The standalone run verified three distinct encrypted objects over HTTPS.
It checked HEAD size and cache policy, full content, exact range bytes
and Content-Range, invalid ranges, missing signatures, modified signatures
and wrong-volume access. Ten SDK phases passed. These local tests used
development builds of Msg, Logic, File and the native issuer with frozen
Gate and SDK fixtures. The selected Rust suites passed 52 tests and six
Python suites passed 84. This covers TLS termination on the download path
only. Uploads still use loopback HTTP in the fixture.

The two-group regression verified the same HTTPS checks during the
PostgreSQL promotion and Logic replacement scenario. The lost-ACK retry
reused the message ID with a single commit. Reads reconciled in 18.779
seconds and voter prefixes matched through [52, 15]. The earlier burst
failure still requires a passing release run.

## Projection wait diagnosis and lock budget

The direct soak on 5d9c813 stopped during batch 72. The failing PTS
request reported an unavailable difference tail after approximately
6.05 seconds. The last sample showed group 1 applied through 7351 and
persisted through 7336, with 15 pending entries. Its maximum projection
wait was 6.002 seconds and maximum quorum read was 615 ms. That evidence
does not identify a PostgreSQL lock, network stall or another specific
cause. The direct run failed the gate.

Projection transactions now limit each PostgreSQL lock acquisition to
one second or the tighter configured limit. The original batch deadline
and foreground visibility rules remain in force. With lookup diagnostics
enabled, Msg and Logic report bounded per-group stage labels after one
second without cancelling the original future. A pending stage can still
complete successfully. The failure reporter counts only recognized
labels and groups, including lock errors and deadlocks.

The isolated PostgreSQL test held an advisory lock on another connection.
The writer timed out with SQLSTATE 55P03, rolled back the cursor change,
preserved the session settings and advanced after release. It checked
the 125 ms session limit and a 75 ms transaction budget separately.
The lost-receipt regression also passed. The selected Rust suites passed
54 tests and the Python suites passed 85. In the two-group promotion and
Logic replacement fixture, the lost-ACK retry committed once, reads
reconciled in 16.489 seconds and all voters agreed through [52, 15].

A single four-group remote burst also passed. The three unaffected
senders finished in 10.744, 11.092 and 10.810 seconds. All 400 writes
were durable with identical voter prefixes through [152, 238, 224, 226].
These functional checks used development builds with frozen Gate and SDK
fixtures. They do not replace six release burst rounds or either 24-hour
soak, and cannot establish that the lock limit fixed the previous stall.

## Related user profiles in split deployments

The user entity page now uses one Logic query for visibility and public
fields. This replaces the channel index and snapshot walk previously
observed during standalone user sync. The standalone and regional fixtures
check the PostgreSQL role executing the page query. Tests cover scoped
pagination, friendship removal, group departure, private assistants and
rejection of peer usernames in responses.

The development run with frozen Gate and SDK fixtures passed 55 selected
Rust tests and 85 Python tests. Two Gates, one Msg, one Logic and two File
workers completed ten SDK phases including one upload and three signed
downloads. The separate two-group remote projection run replaced Logic
and promoted PostgreSQL. After a lost ACK and coordinator kill the retry
returned the same ID with one commit. Reads reconciled in 19.982 seconds
and all voters agreed through [52, 15]. These local checks do not certify
24-hour stability or complete migration of all business SQL.

## Friend entity pages

Standalone channel reads and regional planning now serve friend pages
through Logic. One statement reads both directions and joins the public
profile at the same snapshot. The database regressions check cursor
progress, tombstones, directional aliases, stale cache and assistant
handles. Standalone revocation of friend_id denied both profile and
friend sync. The regional fixture required the planner role in the SQL log.

The selected development suites passed 59 Rust and 85 Python tests.
With frozen Gate and SDK fixtures, the two-Gate, one-Msg, one-Logic,
two-File run passed ten SDK phases. The separate two-group run replaced
Logic and promoted PostgreSQL. A lost ACK and coordinator kill produced
one commit on retry, reads reconciled in 14.953 seconds and all voters
agreed through [52, 15].

Two earlier release results remain separate from these checks. On
03e9fdd the 86,400-second direct run verified 144,100 messages and
1,152,800 receiver rows, but routed verification failed with an unknown
message outcome. On 43abe38 three of six remote burst rounds failed
(deadline, admission-3 and a four-group run with P99 1,942.767 ms).
The final run verified 400 durable writes but none of the three unaffected
senders finished in 12 seconds. Host load alone cannot establish cause.
Neither result qualifies the current build.

## Overdue delivery batches

When a Ready round runs past multiple receipt deadlines, Msg now uses
the admission timestamp of the current dispatch pass to collect all due
groups. The prior comparison against the earliest timer could leave
another expired receipt behind for a further disk round. Future groups
still retain their own deadlines. The regression covers staggered
deadlines, including equality, and two receipts in one group.

The Msg suite passed 119 tests. Of five fixture-only tests, the lost
commit receipt case also passed separately against isolated PostgreSQL.
Two local remote-projection bursts used development binaries with frozen
Gate and SDK fixtures. Both verified 400 durable writes and three
unaffected senders within the 12-second hold.

| Groups | Submit P99 including PTS (ms) | Slowest unaffected sender (s) | Applied prefix on all voters |
| --- | ---: | ---: | --- |
| 1 | 155.401 | 6.348 | [824] |
| 4 | 208.699 | 8.461 | [152, 238, 224, 226] |

Host load was lower than in the failed 43abe38 run. These are functional
observations, with no controlled speedup estimate. Release qualification
still requires all burst rounds and both 24-hour paths on one build.

## Viewer-specific account detail

Operation 37 on the authenticated planner link probes visibility and
then returns the authorized account projection. Operation 36 remains
OpenDirect. A regression checks equal-length admin Direct and profile
requests. The profile query omits peer contacts and masks assistant
handles. The second read must still match the original relationship.
The tests cover a friendship change, assistant disablement, bot follow
state, self contacts and rejection of private fields in a peer response.
Source policy, block checks and grant issuance still run in Msg.

The development run passed 60 selected Rust tests and 87 Python tests.
With frozen Gate and SDK fixtures, two Gates, one Msg, one Logic and
two File workers completed ten SDK phases. PostgreSQL logs showed both
detail reads under Logic. Revoking friend_id from the channel role
prevented detail, profile and friend reads. The two-group run replaced
Logic and promoted PostgreSQL. After a lost ACK and coordinator kill,
retry committed once, reads reconciled in 26.748 seconds and all voters
agreed through [52, 15].

The earlier release 6e32ef5 passed all six remote burst rounds with
P99 values between 72.117 and 290.175 ms. This result predates the
detail changes and cannot certify their capacity or long-run stability.

## Account search and current block policy

Operation 38 on the Logic planner performs exact search, including the
platform username switch, personal visibility, friendship, both block
directions and bot follow state. The username is hidden on ID, phone and
email hits unless the viewer is a friend. Detail probes and authorized
reads now compare block state and compute send permission in Logic.
A friend request cannot proceed after a failed block lookup. The write
transaction checks again under the regional ordering guard or a
standalone transaction lock on the sorted user pair. Both directions
were tested against an uncommitted block. The waiting requests failed
after commit, no application row appeared, and the unblock allowed retry.

The selected suites passed 61 Rust and 87 Python tests. Two Gates, one
Msg, one Logic and two File workers passed ten SDK phases. Planner log
checks covered both username and numeric ID lookup. Removing friend_id
read access denied search. In the two-group replacement and PostgreSQL
promotion fixture, lost-ACK retry committed once, reads reconciled in
26.132 seconds and all voters agreed through [52, 15].

A separate local 60-second development smoke with frozen Gate and SDK
fixtures checked 200 messages and 1,600 receiver rows, P99 295.456 ms.
The direct verifier and service verifier accepted the signed HTTPS
download checkpoint, three File publication counts, both Logic writers
and synchronous standby evidence. The prior 6e32ef5 release smoke stopped
at the outdated checkpoint parser. Its original log passed the corrected
status and service checks, but no 24-hour qualification is inferred.

### Relationship writes through Logic

The isolated phase3-20261231064117 development build exercised eight
friendship and blacklist operations against PostgreSQL. The database
test checked rollback before submission and replay after projection.
With remote channel writes enabled, the two-Gate, one-Msg, one-Logic,
two-File fixture passed ten SDK phases. The probe checked block and
unblock SQL on the Logic writer and rejected a block after revoking
the writer's INSERT privilege. The two-group fixture checked both
operations on the Logic planner connection, then exercised replacement
and PostgreSQL promotion. Lost-ACK retry produced one commit, reads
reconciled in 16.972 seconds and voters agreed through [52, 17].

These checks cover selected paths with a frozen Gate and SDK. The
remaining six commands have database replay coverage here, without
individual end-to-end failover evidence. This run does not establish
24-hour stability or complete migration of Msg database access.

### Direct-message relationship policy

Build phase3-20261231065422 combined directional blocks, active and
removed friendships, and incoming requests in one statement. The
authorization suite ran 15 PostgreSQL tests, including both block
directions and a blocked friend. Across the selected suites 77 Rust
and 87 Python tests passed. The probes read the policy immediately
after both block and unblock, checked the SQL session for each mode
and required denial after the standalone read grant was removed.

Two Gates, one Msg, one Logic and two File processes passed ten SDK
phases. In the two-group failure fixture the lost receipt retry produced
one commit, reads reconciled after 26.749 seconds and all voters agreed
through [52, 17]. A local 60-second development smoke with frozen Gate
and SDK fixtures verified 200 messages, P99 398.201 ms and maximum
472.688 ms. This smoke gives no comparative throughput or 24-hour
stability result. Profile, list and privacy reads have separate paths.

### Relationship lists and point reads

The development fixture phase3-20261231071059 ran 78 Rust and 87
Python tests. Seven relationship queries were compared with database
state after each replayed transition. Fragment tests covered changed
content, truncation and mismatched offsets. Whole-list responses larger
than 960 KiB repeat the query for each fragment. End-to-end coverage
used small lists and did not measure the cost of large lists.

The two-Gate, one-Msg, one-Logic, two-File test passed ten SDK phases.
Revoking column reads denied pending requests and blacklist listing.
Both standalone and regional probes checked the SQL connection and
read the blacklist after adding and removing a peer. The two-group
Logic replacement and PostgreSQL promotion test reconciled reads in
26.590 seconds. The lost-ACK retry committed once and all three voters
agreed through [52, 17]. This run used frozen Gate and SDK fixtures and
does not certify 24-hour stability.

### Coordinator ReadIndex silence

A prior direct soak ended during a head request after 6.047 seconds
with "difference view unavailable". That log does not establish which
stage stalled. The coordinator now issues at most one additional
ReadIndex after 750 ms of silence within the original deadline. Tests
drop both initial follower responses in a three-voter group and check
that a new nonce recovers the read without advancing the applied prefix.
Separate tests cover late confirmation, explicit refusal, cancellation,
queue saturation and loss of both rounds.

The local phase3-20261231072327 development fixture passed 72 selected
Rust and 87 Python tests. The 60-second direct smoke verified 200 messages
at P99 916.592 ms with one above one second. The timed routed smoke
verified 200 messages and 1,600 receiver rows at P99 566.173 ms via both
followers. The first routed setup used an outdated monolith migrator.
The rerun used the d3a87e7 migrator and frozen Gate and SDK binaries.
These samples ran under different host loads and cannot establish a
latency improvement. In the Logic and PostgreSQL failover test, a retry
after lost ACK and SIGKILL committed once, reads reconciled in 26.801
seconds and the three voters agreed through [52, 17]. The original
24-hour failure still requires a full-duration rerun.

### Directory-routed split soak

The routed runner now requires remote projection and validates the same
Logic, File, lease, synchronous standby and service RSS evidence as the
direct runner. It also checks empty Gate seeds, distinct follower
registrations on each Gate, the three advertised voter addresses and
their serving or follower readiness on every batch. Logs from older
embedded routed runs cannot qualify against these requirements.

Development fixture phase3-20261231074402 passed 79 selected Rust and
106 Python tests with a frozen SDK. The first routed 60-second run
failed the unchanged 1,000 ms threshold at P99 1,016.897 ms. Its second
batch had maximum SDK head and submit queue times of 410.344 and
460.157 ms. The direct smoke passed at P99 650.977 ms. After the
concurrent capacity stage ended, the routed repeat passed at P99
378.858 ms with both followers handling writes and all service checks
complete. Each run checked 200 messages. These shared-host observations
do not establish causality or 24-hour stability.

### Directory withdrawal and joint failover

Development fixture phase3-20261231080033 passed 79 selected Rust and
108 Python tests. With a frozen SDK, two Gates each kept one live link
while follower 2 lost readiness and reconnected to it in term 1. After
Logic replacement, coordinator loss and synchronous PostgreSQL standby
promotion, both Gates registered both follower slots under leader 3
in term 2. The recovery probe recorded 22.287 seconds. Three files
were claimed across two File processes. All three voters agreed through
[52, 17]. This local fault sequence does not establish cross-host
behavior or 24-hour stability.

### Channel-bound direct send policy

Development fixture phase3-20261231081634 passed 95 selected Rust tests
including 15 database authorization cases, plus 109 Python tests. The
assistant replay case checks both directions, a wrong channel despite
friendship, and a disabled assistant. The remote response must match
both participants and the channel. Ordinary pair reads retain their
17-byte reply. Direct send checks require a 25-byte reply.

With frozen SDK clients, two Gates, one Msg, one Logic and two File
workers passed ten SDK phases. SQL logs attributed the combined
authorization read only to logic-channels in standalone and only to
logic-planner in the two-group fault test. Neither log showed the
previous separate user type query. Following follower withdrawal,
Logic replacement, coordinator loss and PostgreSQL standby promotion,
the recovery probe recorded 22.608 seconds. Both Gate pools tracked
the primary writer from node 1 term 1 to node 3 term 2. Voters agreed
through [52, 17]. This local run does not measure throughput or certify
24-hour availability. Non-friend privacy settings still use a separate
read.

### Recipient privacy in the direct policy snapshot

Development fixture phase3-20261231083316 passed 98 selected Rust tests
including 16 authorization cases and two migration checks. The final
Python suite passed 111 tests. With frozen SDK clients, the two-Gate,
single-Msg, single-Logic and two-File fixture passed ten SDK phases.
PostgreSQL logs in both split deployments showed the recipient privacy
subquery in the Logic statement. The 26-byte direct reply carries the
decision. No privacy document crosses this link. Old Msg clients can
still request the 25-byte reply during a Logic-first upgrade.

The first joint failover hit the 30-second coordinator listener timeout
after synchronous standby promotion. The truncated logs did not isolate
the cause. A second attempt failed the withdrawal assertion even though
both completed Gate logs recorded directory withdrawal on slot zero.
The verifier now uses actual registration slots and newline-terminated
records. Listener timeouts report bounded per-voter stage counts and
positions without raw log tails.

Three consecutive reruns with unchanged deadlines reconciled reads in
22.519, 17.080 and 13.336 seconds. Nodes 2, 2 and 3 respectively took
over from node 1. All three voters agreed through [52, 17] each time.
These local runs shared a host with capacity tests. The initial timeout
remains unexplained and the reruns do not establish 24-hour stability.

### Coordinator admission under a stalled PostgreSQL connection

Development fixture phase3-20261231085615 passed 99 selected Rust tests
and 112 Python tests. The guard tests include a silent TCP peer, a shared
drain lock held by a previous transaction, proof of session lock release
while that transaction remains open, and acquisition by a waiting writer.
Each admission attempt now has a five-second budget. The three-second
server lock timeout applies only to its drain transaction. The elected
coordinator retries admission before starting application components.

With frozen SDK clients, the monolith and the two-Gate split fixture
each passed ten SDK phases. During PostgreSQL outage the three voters
compacted through 37 and retained acknowledged entry 38. The old writer
exited and the successor waited. After database recovery the SDK verified
the original ACK and contiguous reads and writes through a common prefix
of 42. The routed two-group failover reconciled in 18.362 seconds with
both coordinator startup sequences verified and matching prefixes
[52, 17]. These local tests cover specific admission stalls. They cannot
identify the cause of the earlier listener timeout or prove 24-hour HA.

### SQL visibility during a capacity batch

The direct run at d3a87e7 failed after 72 completed batches. The last
sample (1.81 seconds old) showed group 1 at applied 7351 and persisted
7307, after the previous target of 7251. SQL was checked before the
existing durability audit. The missing row count was not captured.
The failure is consistent with a projection race but cannot establish
the reason for that particular mismatch. The failed run stays failed.

The soak now captures applied positions after SDK verification, waits
for the same 20-second projection and voter checks, then compares the
SQL join exactly once. Short Raft runs can wait on a strict prefix
only. Other mismatches and all standalone discrepancies fail immediately.
Run `python3 scripts/test_batch_projection.py` with PostgreSQL tools on
PATH to test the visibility boundary. An isolated backend held 44 of
100 rows uncommitted. The comparison saw all 100 after commit and
rejected a missing outbox row. This test controls the SQL transaction
directly without running consensus.

The revised capacity driver ran with copied scripts and unchanged
6e41048 release binaries (phase3-20261231075857). Direct and routed
60-second tests each verified 200 messages, P99 436.917 and 653.613 ms.
While a separate four-group run overlapped a four-second projection
delay experiment, both exceeded the one-second limit. Group P99 ranged
from 1118.357 to 1259.852 ms and the delay run measured 1242.753 ms.
The latter saw all rows already visible at both pre-audit samples.
A separate ten-batch run verified 4,000 messages and 32,000 received
rows across four groups, with P99 754.379 to 877.392 ms. All votes
agreed through [1200, 3155]. These diagnostics do not qualify as a
24-hour release run.

A separate repeat delaying the 200th projection by four seconds passed
at P99 812.075 ms, maximum 1026.607 ms. The first and second pre-audit
samples saw 100 and 200 committed rows. Only the controlled PostgreSQL
test above forced the partial visibility window at comparison time.

## Direct message event routing

Wire sends and accepted `sync/submit` requests use the same Logic lookup
for `system_user.message_received` and `assistant.message_received`.
The lookup receives only the channel and sender IDs. Logic derives the
peer from the Direct endpoints and reads both user types in one statement.
System senders cannot trigger another system event. An assistant event
requires an active owner and assistant plus matching provisioning source
and owner ID. A configured remote reader uses the administrative read
link or the moderation link. Lookup failure suppresses the notification
without falling back to a local permission decision.

The request trace follows both the regional projection wait and the
notification task via msgtrans metadata. Outbound application events keep
their independent event IDs and existing payloads. Group sends skip the
lookup. Regional submit retries served from a confirmed receipt return
before dispatch. Delivery remains best effort. A process exit or failed
projection barrier can lose an external notification. The submit path
uses the type returned by the committing writer, without a message reread.

The standalone Direct writer accepts an existing active owner binding
and a login notice paired with a system account. Other assistant opens
are denied, including a normal account supplying the login notice source.
The trusted provisioning transaction and regional projection fill missing
participant rows using the channel creation time. This preserves existing
visibility preferences and keeps participant checks in force.

The concurrent welcome regression reproduced a PostgreSQL deadlock
between the unique deduplication key and the channel head. Both senders
held a shared channel lock. Assistant sends now acquire a NO KEY UPDATE
lock on that channel before competing for the key, retaining the shared
account locks during authorization. This covers assistant sends only.

Local verification passed all nine assistant integration tests with
isolated PostgreSQL and Redis. The concurrent welcome and restricted
agent routing case passed five additional runs. The replay test applied
each command twice, compared both databases and checked the two active
participants. It also covered disabled assistants, unrelated senders,
system recipients and system-to-system suppression. The independent
Logic test exercised recipient lookup over msgtrans and rejected calls
from a Gate lease. Two request trace tests, ten monolith SDK phases and
117 Python harness tests passed. These checks do not certify external
webhook delivery or the 24-hour Raft soak.

## Submit retries and channel heads

Standalone wire sends, server messages and `sync/submit` now advance the
PTS head, last message, timestamp and count in the message transaction.
The Logic helper uses the regional projector's ordering predicate and
returns the updated row with its trigger-assigned sync version. A cache
refresh only touches resident embedded channels and ignores an older
count. The split channel reader bypasses this cache. No handler writes a
cached channel back to PostgreSQL after the transaction.

`sync/submit` carries the committed message type locally only when the
transaction inserted a new row. A receipt replay and a duplicate found
inside the transaction both retain their original client response and
skip the notification. The RPC no longer clones the request to reconstruct
a missing projection. Regional Direct notifications still wait for a
projection barrier outside the ACK path. Recovery of missing durable
rows belongs to the writer and replay process.

The PostgreSQL tests checked the returned head, repeat and stale PTS,
rollback and group dispatch. The submit test checked the public receipt
fields and the absence of new-write effects on both replay paths.

Local monolith and split runs passed ten SDK phases each. The single
Msg run audited all 12 populated channels after login retry, assistant
dispatch and SDK traffic. Both heads and counts agreed with the ordered
message rows. The routed two-group crash run replaced Logic and
PostgreSQL, recovered in 22.564 seconds and matched voter prefixes
through [52, 17]. These runs do not establish sustained capacity.

## Independent projection connections per Raft group

A prior two-group soak at `6e41048` stopped during batch 73 with a
six-second head read failure. The last sample showed 16 unprojected
entries in group 1, five active projection waits and a maximum projection
wait of 6013.408 ms. The maximum ReadIndex wait was 424.252 ms in that
group. The log showed a pending group 1 write and group 0 cursor RPC.
This does not establish whether the original stall started in transport,
Logic or PostgreSQL.

Each projection group now connects lazily to Logic over its own mTLS
msgtrans connection. Bootstrap and recovery use slot zero. Other groups
start with the seed selected by bootstrap, then rotate independently.
Allow up to one projection connection per configured group on the active
coordinator, at most 16. The connection lock, error invalidation and
deadline cleanup are scoped to that group. A timeout still requires a
fresh durable cursor check before resuming writes. Cross-group visibility
requirements and the six-second read deadline are unchanged.

The directory integration test holds a group 1 TLS handshake open while
group 0 reads a real cursor through a relay. After group 1 times out,
group 0 must return the same cursor without a new connection. All four
directory tests passed with the default thread stack. With
`PRIVCHAT_LOOKUP_FAILURES` enabled, the acceptance report separates
groups still behind the requested projection at timeout from groups
missing quorum confirmation. Only bounded group numbers are reported.

The local four-group burst persisted all 400 sends and all three voters
matched through [152, 238, 224, 226]. Per-worker submit P99 ranged from
114.080 to 138.615 ms. The two-group routed crash scenario switched
Logic and PostgreSQL, recovered in 14.812 seconds and matched through
[52, 17]. The split single-Msg fixture passed ten SDK phases and checked
12 populated channels. These short runs used local development binaries
and do not qualify the release soak.

## Batch SQL audit v5

The short and sustained group fixtures now compare the channel's commit
and message ranges in one PostgreSQL snapshot, then check the matching
dispatch event. The outbox stores Group as database type 1 while the
commit uses wire type 2. The original join could accept a message in the
wrong channel or hide an extra message at a committed PTS.

A private PostgreSQL test held back 44 of 100 rows, committed them at
the barrier, then injected 11 inconsistent states. Both modes rejected
each state and ignored an unrelated channel with overlapping IDs.
The Python suite passed 120 tests. With local release binaries from
`8ad6aa2`, an initial direct run verified 200 messages but failed latency
at P99 1114.721 ms. The largest observed SDK head queue wait was
848.529 ms. The pinned routed and direct smoke scripts subsequently
verified 200 messages and 1,600 receiver rows each, with P99 259.851
and 263.292 ms respectively. These smoke results do not certify the
latest server code or explain the earlier latency failure.

### Regional single-channel PTS reads

`sync/get_channel_pts` now asks for one head through the same ReadIndex
path as the batch RPC. The WAL reader slot is released before the Logic
visibility lookup. The regional read guard remains held through response
construction so membership changes cannot race the authorization check.
An unapplied PostgreSQL projection can leave the WAL ahead, and Logic may
also observe a newer projected head while the lookup is in flight. Return
the higher PTS only for a visible channel. A pending head alone never
grants access. Difference pages still need their payload and use the
separate tail reader.

Local dev builds passed the ten SDK phases in both monolith and
two-Gate / one-Msg / one-Logic / two-File mode. The latter verified four
Logic file lookups and checked committed heads and counts for 12 channels.
The routed two-group crash fixture with Logic and PostgreSQL failover
observed identical applied prefixes through [52, 17] on three voters.
Its measured recovery was 22.978 s in this run. These checks establish
functional behavior only. They do not certify production latency or
24-hour stability.

### Matching soak P99 to a single send

Each 100-send Raft soak batch retains `components_us` alongside
`latency_us`. Both arrays use ascending total time with ties in PTS
order. Each pair contains SDK preparation (including the head lookup)
and submit time in microseconds. No message IDs or payloads are added.
Release verification rejects missing pairs, negative or non-integer
times and pairs exceeding their own total. Older logs remain readable
by the status tool but cannot supply this release evidence.

The direct and routed release reports select `paired_p99` from the
entire run, breaking ties by batch then PTS order. The remaining
`other_us` is time outside those two measurements. This does not
attribute SDK actor queue maxima or server journal waits to the selected
send. The aggregate P99 and burst completion thresholds are unchanged.

### WAL reader contention during projection catch-up

After a quorum read, Msg tries to reserve a WAL reader immediately.
If all slots are busy, it observes the same PostgreSQL projection targets
used by the fallback while waiting up to 40 ms for a slot. A projected
result can finish admission before that timer expires. If both paths are
ready on the same poll, projection wins. Only the permit path may start
a blocking WAL job. Losing the permit race does not count as an incomplete
mandatory projection barrier.

Single and batched heads and difference pages require the owner groups'
full positions plus policy floors for unrelated groups. Unknown batch
routes require all positions. Sender admission always requires the full
vector to rule out a duplicate claim in a different group. This change
does not relax ReadIndex, membership checks, WAL durability or the
fallback barrier.

The local dev build passed 18 targeted tests and the ten SDK phases
with independent Logic and File. One four-group burst verified all
400 dispatch rows and matching voter prefixes, with P99 352.642 ms
and the last unaffected sender observed at 9.016 s. A separate
two-group routed crash test with Logic and PostgreSQL failover recovered
in 13.665 s. The unit tests force reader exhaustion. The burst does
not establish how often that condition occurred or prove a speedup.

### Device list ownership and rollout

`device/list` takes the user and current device from the authenticated
RPC context. The body cannot select another account or override
`is_current`. Msg waits for the regional read barrier, calls the Logic
entity reader and combines those rows with live connection state.
Single-process deployments execute the same query in embedded Logic.

Deploy Logic before Msg. The authenticated msgtrans directory link
uses operation 43 with a positive owner ID and the existing trace
metadata. The reply echoes that ID. An unavailable remote reader, invalid
reply or expired lease fails the lookup without switching to Msg's pool.
The bounded reply rejects oversize lists instead of truncating them.

Before enabling the new Msg, grant the following reads to the configured
standalone channel role and regional planner role. Replace
`channel_writer` with the deployed role name.

```sql
GRANT SELECT (user_id, device_id, device_type, device_name, device_model,
              os_version, app_version, session_version, session_state,
              last_active_at, last_ip, created_at)
    ON privchat_devices TO channel_writer;
GRANT SELECT (user_id, device_id, app_id, status, token_first_used_at, log_id)
    ON privchat_login_logs TO channel_writer;
```

The baseline device table has no `app_id`. Use the latest non-blocked
login for the same user and UUID, breaking time ties by log ID. Without
such a record, return the empty string and derive the display name from
the device type. No login token or login IP is needed for this read.

The directory integration test used PostgreSQL and authenticated
msgtrans to compare embedded and remote rows, including a shared UUID
with different app IDs, a blocked login, missing history, Gate refusal
and an inactive Msg. The documented column grants were also checked
with a temporary PostgreSQL role. The ten SDK phases passed for both
layouts and the routed two-group Logic and PostgreSQL failover fixture
recovered in 13.482 s. Those SDK phases do not invoke device/list.

### Slow remote projection acknowledgements

After two seconds without a reply on an established projection connection,
Msg may open one independent msgtrans connection to the next configured
Logic endpoint and request the durable cursor. A single-endpoint deployment
uses a second connection to that same service. The probe uses the original
trace, Msg grant, writer term, group and identity. It carries no entries.
The original RPC remains live and the existing total projection deadline
covers both paths. A stalled initial TLS handshake still uses the ordinary
connection timeout.

A cursor probe can resolve a pending write only at the exact attempted
index and log term. The previous cursor is inconclusive. If that read
overtook the write, Msg can recheck on the same independent connection
after successive delays of 250, 500 and 1,000 ms. Each read requires the
same live grant. Four unchanged observations leave only the original RPC
in flight. Another prefix, a term mismatch or a writer
fence fails closed. A transport error on the probe leaves the original
RPC in charge. If the original request was a cursor lookup, the usual
Msg WAL proof checks still apply to the returned cursor. A successful
probe replaces only the same stalled connection in that group's slot.
No business write is replayed by this probe.

The PostgreSQL integration fixture holds a group member update until it
has crossed a TLS relay, then commits the lock holder and stops forwarding
without closing either socket. A second seed confirmed the committed
prefix and served the following cursor lookup under a one-second deadline.
This simulates a missing reply after commit. It cannot establish the cause
of the earlier batch 73 failures or certify a full-day soak.

With development service binaries, both 200-message smoke runs passed
(direct P99 446.033 ms, routed 328.725 ms). The two-group routed crash
fixture recovered in 22.373 s with Logic and PostgreSQL failover and
matching applied prefixes [52, 17]. The ten standalone split SDK phases
also passed. The SDK and auxiliary tools were reused from an earlier build.

For historical comparison, revision `f2bdb9f` passed its direct 24-hour
gate over 1,441 batches and 144,100 messages in 86,429.483 seconds.
All voters agreed through [58, 144409]. Aggregate P99 was 728.557 ms,
with 629 messages at or above one second and worst batch P99 4313.417 ms.
Maximum positive process RSS growth after warmup was 112 KiB. Its routed
run stopped after 507 batches with an unknown send outcome. This earlier
direct result does not certify the current four-service deployment.

### Confirming an ambiguous single device send

A keyed, accepted ordinary send may lose its Raft apply reply. The
coordinator keeps the channel and claim guards, drops the preparation
transaction and requests a new quorum and projection barrier. Within
the existing 500 ms recovery budget it then calls Logic once. A lost
reply never authorizes proposing the message again.

Operation 44 carries the attempted sender, device session version,
local ID, channel, message ID, PTS, commit event ID, creation timestamp
and device UUID. The first eight fields are big-endian 64-bit values
followed by the 16 UUID bytes. The trace remains in msgtrans metadata.
A positive answer echoes all 80 bytes after the success and match flags.
Upgrade Logic before Msg. A peer that does not support this operation
cannot confirm an uncertain send. The caller must preserve the original
idempotency key when retrying.

Both embedded and remote Logic lock the current device session for
share and verify the registry, commit and live message in the same
transaction. A missing commit, ambiguous partition match, mismatched
timestamp, changed session or a deleted, revoked or rejected message
cannot yield a positive answer. A failed check leaves the result
unknown. Ordinary retry lookup and batch submission are unchanged.

The isolated PostgreSQL replay test exercised the recovery decision with
a fresh barrier, a failed barrier, a timeout, changed session, mismatched
fields and unavailable messages. The msgtrans directory integration
test checked the remote proof including a deleted commit and an unsigned
local ID above the signed integer range. Both SDK layouts passed ten
phases. The two-group crash fixture lost an ACK, killed the coordinator,
and recovered the same message ID and one commit in 14.424 seconds.
That retry exercises end-to-end idempotency. The focused tests exercise
operation 44 directly.

### Standalone preflight evidence

The final verifier now requires the delegated assistant recovery check
and a single positive channel reconciliation count in their original
sequence. The service fixture compares the last message, time, count
and server head fields against all message-bearing channels. A missing,
duplicate, zero or malformed count is insufficient evidence.

For profile `phase3-20261231104654` (server `c896af6`), the original
verifier expected five final lines and rejected the added channel check.
A separate copy of the corrected verifier rechecked the unmodified build,
scripts, logs and recorded summaries twice before starting long tests.
Both reports agreed on 12 reconciled channels, the assistant check and
the two 200-message smoke runs (direct P99 226.185 ms, routed 217.737 ms).
The original verifier failure remains part of that run's history.
The separate preflight report is not a release or 24-hour certification.

## Device session reads in split deployments

Deploy Logic before enabling the updated Msg readers. Operation 45 on the
existing msgtrans moderation link reads the device session version and state
for connection authentication, token refresh and login version lookup.
The reply binds the user and device UUID. A missing row is distinct from a
failed request. With a remote reader configured, loss of its lease or an
unsupported operation fails the request without retrying against local SQL.
The monolith uses the same Logic query in process.

Standalone channel writers use the Logic channels connection. Regional
readers wait for the policy projection floor under the ordering guard and
use the Logic planner connection. An unrelated message suffix can remain
unprojected. Both split fixtures require the tagged session SELECT in the
PostgreSQL log and reject any unexpected reader. This check covers the
session lookup only. Device mutations and administrative queries still
require a separate audit before revoking Msg database access.

Local debug validation passed ten SDK phases each in monolith and
two-Gate standalone directory mode, including separate SQL attribution in
the latter. The routed two-group crash fixture replaced Logic, promoted
PostgreSQL and confirmed matching applied prefixes [52, 17] on three
voters. Recovery took 22.613 seconds in this run. These functional tests
do not establish release capacity or 24-hour stability.

## User-scoped administrative device reads

The authenticated management routes `GET /api/service/users/{user_id}/devices`
and `GET /api/service/devices?user_id=...` share the Logic owner list used
by device/list. Security reset, unban and per-user security inspection use
the same source for device enumeration. The admin response keeps its
existing app_id mapping from app_version. Devices without activity follow
active devices, with creation time and UUID breaking ties. The remote
response is subject to the same 1 MiB bound as device/list. A failed read
aborts the operation before any security changes.

The directory fixture checks both HTTP responses against the owner's UUIDs,
checks authentication and attributes both SELECTs to Logic. It revokes
last_ip access from channel_writer and requires both requests to fail,
then restores the grant. The regional crash fixture repeats the positive
checks on both sides of failover. Global administrative queries use the Logic path below.

## Global administrative device reads

Operation 46 carries a bounded page request or UUID detail request over
the authenticated Msg reader link. Upgrade Logic first. An unsupported
request, missing lease, invalid reply or denied SQL grant fails closed.
The reply echoes the complete query and is limited to 1 MiB. The response
omits session state, session versions and account identifiers.

The unfiltered /devices endpoint clamps page to at least 1 and page_size
to 1 through 100. Logic reads count and page in a single read-only
REPEATABLE READ transaction. An empty page retains the total. Ordering
uses descending activity with nulls last, then descending creation time,
ascending user ID and ascending device UUID. Separate HTTP requests have
separate snapshots. The UUID-only detail endpoint returns the first
matching record in this order, because the device key includes user ID.
Use the owner endpoint for account-specific records.

The split fixture checks the first and out-of-range pages, missing and
present details, and SQL attribution for page, count and detail before
and after failover. Standalone revocation of last_ip must prevent both
global and owner queries until the grant is restored. This migration
does not move device mutations or activity updates.

## Device state commands

Upgrade Logic before Msg. DeviceManagerDb now sends registration, logout,
session increments, per-user bumps, kicks, revocation, reactivation,
OHOS correction and activity updates over the existing authenticated
msgtrans link. The monolith runs the same Logic command in process.
A configured remote writer never falls back to the embedded pool. A lost
reply from a standalone write can leave its outcome unknown. The transport
does not automatically retry a version increment.

* Operation 48 uses the standalone channel writer, its advisory drain lock,
  the Raft metadata exclusion check and the final Msg lease check inside
  the business transaction. Grant the channel writer INSERT and UPDATE
  only on the device columns in scripts/gate_msg_e2e.py and add SELECT on
  kicked_at, kicked_by_device_id and kicked_reason. DELETE is unnecessary.
* Operation 47 uses the regional planner. With Msg's ordering guard held,
  Logic locks the user's device rows, executes the command, computes a
  DeviceChange and rolls back. Msg checks the echoed command, result,
  owner and image, then submits the change to Raft and waits for projection
  before returning the version. A no-op logout produces no new image.
  The planner needs SELECT, INSERT and UPDATE on the relevant device columns.
* Activity observations use the same path but update only last_active_at
  and last_ip. They skip Raft. Logic requires an active matching session
  version and rejects older timestamps. Regional registration sends this
  best-effort update only after projection. Replay never restores an old IP.
* An OHOS metadata correction is a version-checked state change. Deploy
  matching projection code across Logic replicas so existing rows also
  receive device_type on replay. Re-login restores kicked and revoked
  devices, while frozen and pending-verification states are retained.

Call push still reads device sessions in separate transactions. This
change alone does not permit removing the root server database pool.

Local debug validation passed monolith SDK traffic and the routed two-group
crash exercise with Logic and PostgreSQL replacement. Recovery took
13.876 seconds and three voters agreed through [52, 17]. The first
standalone directory run returned internal error 4 while creating a Direct
during the restore-denial probe. Two complete repeats on the same binaries
passed, including SQL attribution for registration. The initial cause
remains unresolved. The probe now emits per-invocation diagnostic counts
on failure without including command arguments or database log contents.
These runs do not establish 24-hour stability.

## Call push registration and cancellation

Logic owns the token binding transaction. It locks the active device
session, validates its version and platform, serializes physical-token
transfers across accounts, and reconciles active call notifications before
commit. RPC unregister requires the authenticated session version too.
A stale unregister cannot cancel deliveries for a later login. The
in-process administrative helper retains its unversioned cleanup behavior.
Delivery tokens remain in PostgreSQL and on the authenticated msgtrans
request. Replies contain a request nonce, deployment mode and status.

Upgrade Logic before switching Msg. Operation 50 uses the standalone
channel writer and rejects databases containing Raft state. Operation 49
uses the regional planner, verifies the recovered slot-one coordinator
term, node and boot, and holds the projector binding through commit. Both
paths require the live directory lease and check the PostgreSQL writer
lock before and after the business change. There is no automatic RPC
retry on uncertain commit. The call data, projection tables and directory
must be accessible to the selected Logic writer in the same database.
The regional writer needs access to the writer-drain advisory lock,
the directory lease check and a shared row lock on the projector.

For call push, grant the Logic writer SELECT, INSERT, UPDATE and DELETE
on privchat_call_push_devices, SELECT, INSERT and UPDATE on
privchat_call_push_outbox, USAGE on its id sequence, and SELECT on
call_id, state and document plus UPDATE on updated_at for the call row
lock. Device session checks use the existing device grants. See the
standalone fixture for the exact statements.

The call state machine still invokes Logic reconciliation inside its
existing transaction. Managed RTC settings and the call state machine still use the root runtime.
The delivery worker is described below.

## Call push delivery in Logic

Both deployment modes use the Logic outbox worker and HTTP adapter.
For independent delivery, configure each eligible Logic replica in
`--reads` mode with `PRIVCHAT_CALL_PUSH_CONFIG` pointing to a private
JSON file. Use the existing standalone channel writer or regional planner
and the same provider settings across replicas. For example, a deployment
using FCM alone can load this file on Logic.

```json
{
  "enabled": true,
  "fcm": {
    "enabled": true,
    "service_account_path": "/run/secrets/fcm.json"
  }
}
```

FCM also accepts project_id and https_proxy. APNs uses an apns object
with enabled, bundle_id, team_id, key_id, private_key_path and use_sandbox.
The worker loads private keys from local files. Never place credentials in
msgtrans metadata. No environment option accepts a test HTTP endpoint.

Enable call.push on Msg with a retry limit of 1 through 8, configure its
remote Logic writer and set `PRIVCHAT_REMOTE_CALL_PUSH=1`. Msg retains
the scheduling tick after the call lease sweep. It checks the platform
on Logic before registering a token. Each tick requests at most 32
one-item operations over authenticated msgtrans. The reply carries only
the mode, limit and work status. If the configured Logic link or provider
is unavailable, registration and delivery fail closed. With the flag
absent or zero, the embedded worker uses the existing Msg push settings.

Operations 51 (regional) and 52 (standalone) carry a one-byte attempt
limit. Zero requests the APNs/FCM availability mask and never sends.
A nonzero request uses the binding transaction's writer and lease checks.
Allow one concurrent dispatch per Logic process. Only dispatch gets a
four-second server budget and a 4.5-second caller budget. HTTP delivery
is capped at three seconds or the remaining notification lifetime.
Normal lookups retain their 400 ms server and 500 ms client limits.

The worker locks the call before the outbox item and rechecks membership,
blocks, participant state, token ownership, session version and expiration.
An ambiguous provider response can be delivered more than once. Retries
use the same delivery ID. Invalid-token removal runs after commit with
an exact token and session version comparison to preserve rotations.
The worker needs the binding grants above plus ordinary APNs token reads,
contact policy and membership reads and the column grants required by
PostgreSQL row locks. See scripts/gate_msg_e2e.py for the standalone grants.

The directory integration test also starts a standalone Logic listener
inside the test process. A registered Msg uses mTLS and msgtrans to bind
an iOS device and request delivery of a live incoming call. A loopback
HTTP receiver verifies the normalized device path, VoIP header, call ID
and recipient. The test requires a single sent attempt in PostgreSQL and
an empty subsequent dispatch. This listener uses the fixture provider
with proxies and redirects disabled. The separate regional Logic process
exercises expired notifications and rejection of stale writers. Neither
test establishes delivery to a real device through APNs or FCM.

The Phase 3 directory harness provisions the same channel_writer grants
as the standalone SDK run. It starts the call before registration and
requires registration to create a pending notification with zero attempts.
The writer can advance delivery status but cannot change the recipient
device, edit the call document, read the outbox error field or delete
outbox entries. Manual Cargo runs without a frozen binary directory can
use the disposable database owner. Only the restricted run qualifies for
the release check.

## Long-lived msgtrans connections

Directory, projection and File owner RPC clients receive matched responses
through the msgtrans request registry. The TCP adapter also emits a
MessageSent diagnostic for each write. Leaving the separate event stream
attached without a consumer can fill both bounded queues and block further
responses. With msgtrans ba82b70 and a queue capacity of four, the ninth
sequential echo request timed out on the unmodified client.

RPC-only clients now take and drop that stream before connecting. Outbound
Raft lanes do the same before HELLO. The receiving peer handles Raft frames
on its listener. Gate and routed ingress still consume events for inbound
traffic. No msgtrans wire fields, queue sizes or RPC deadlines change.

Run the rpc_pipe test in privchat-internal with the directory-link feature.
It checks each numbered response on one connection for 64 requests with
four-slot queues and 20,000 requests with default queues. This isolates
a transport stall. Attribution of a previous soak timeout still requires
evidence from the corresponding projection path.

## Call persistence in Logic

The call_store module in privchat-logic owns PostgreSQL operations for
control command replay, user occupancy, call documents, signalling, RTC
settings and effect delivery. Both signalling and control commands take
the same transaction-scoped command lock before checking either journal.
Saving a call also reconciles device notifications, queues state and
terminal effects, and removes terminal peer signalling state as applicable.

The compatibility service still starts transactions, checks policy and
executes external effects. It holds the selected effect row across
dispatch. Other workers skip that row. Linking the history message and
marking the effect complete commit together. A rollback releases the
claim and discards the history link, so retries must retain the existing
call-summary deduplication key.

Independent Logic can handle expiry, reads, invitations and transitions
using the options below. Signalling and RTC administration can use the
same writer with dedicated database roles.
The separate remote device binding and push delivery options are unchanged.

## Independent Logic call expiry

Set PRIVCHAT_CALL_SWEEP_DATABASE_URL on every participating Logic
process running with --reads. The startup check verifies that the
sweep pool points at the same application database as the directory.
The standalone role's grants are listed in CALL_SWEEP_GRANTS in
scripts/directory_fixture.py. A regional role additionally needs access
to the projector and cursor for the existing writer fence, including
permission to take the projector row lock.

Enable PRIVCHAT_REMOTE_CALL_SWEEP=1 on Msg with standalone remote
channels or regional moderation planning. Zero or unset keeps embedded
execution. Deploy Logic first. When enabled, an unavailable remote writer
fails the sweep and the next worker tick retries it. Msg never retries
the operation against a local database.

Msg schedules the work. Operations 53 (regional) and 54 (standalone)
carry no business parameters. A single Logic process admits one sweep
at a time, with a four-second server budget and a 4.5-second client
budget. A pass removes expired peer records, then considers at most
100 calls in ascending update time and call ID order. Each call has
its own transaction with a fresh writer and lease check. Locked calls
keep their position for the next pass. Expiry commits the document,
version, push reconciliation, terminal cleanup and effect records
together. A partial pass can commit a prefix before a timeout. The
next pass reloads current state and excludes terminal calls.

This path runs independently of HTTP provider configuration. The
compatibility process still dispatches chat history and media effects.

## Remote call snapshots and active calls

Enable PRIVCHAT_REMOTE_CALL_READS=1 on Msg with standalone channel
writes or regional moderation planning. Leave it unset or set it to
zero for embedded lookups. The remote path requires Logic --reads
with PRIVCHAT_CALL_SWEEP_DATABASE_URL on every endpoint. Grant the
sweep role SELECT(component,revision,settings) on
privchat_component_config as well as the expiry grants. This operation
can expire a call and cannot use a read-only replica.

Msg checks the configured runtime and waits for projected permission
changes. It sends the authenticated user ID and either a positive call
ID or zero for the active list via msgtrans operation 55 (regional)
or 56 (standalone). The trace remains in metadata. Logic checks the
current writer, RTC enablement under the configuration lock, membership
and participation. An unauthorized caller cannot trigger expiry.
A single transaction produces the snapshot and reconciles any resulting
effects. Active calls are locked in ID order and filtered after expiry.
The reply binds the mode, user and lookup to public CallSnapshot values.
Device claims, credentials and signalling payloads stay out of the
response. An unavailable Logic endpoint, invalid response or stale
writer fails the request without falling back to embedded reads.

The compatibility runtime still resolves deployment credentials and
loads managed RTC settings on Msg. This option covers call state lookups,
including recipient checks for state notifications. It does not relocate
invite, mutation or signalling commands.

## Remote call invitations

Start Logic with `--reads`, `PRIVCHAT_CALL_CONFIG` and
`PRIVCHAT_CALL_MUTATION_DATABASE_URL`. Set `PRIVCHAT_CALL_INVITE_DATABASE_URL`
to the same business database using the dedicated invitation role.
The restricted `CALL_INVITE_GRANTS` fixture in `scripts/directory_fixture.py`
shows the required permissions. Upgrade Logic and Msg together before
enabling `PRIVCHAT_REMOTE_CALL_INVITES=1` on the registered standalone
writer or regional planner. The invitation request layout has changed.

Msg sends the authenticated actor, device, proposed call ID and invitation
request. Logic holds the RTC settings lock while it resolves the current
configuration, checks media credentials and admits the call. The remote
invitation path requires no PostgreSQL connection on Msg. The embedded
path shares the same transport checks, participant limits and timeouts.

Operations 57 (regional) and 58 (standalone) use msgtrans with trace
metadata. Logic checks writer ownership and the caller lease, serializes
commands by actor, device and command ID, checks membership even on
replay, then locks participants in user ID order for new calls. Creation
is insert-only. State, effects, push reconciliation and the reply journal
commit together. Retry an ambiguous response with the original command ID.
A new proposed call ID does not change the fingerprint. A missing endpoint
or stale writer fails the request without a local retry.

The directory fixture races two invites, replays the winner, changes its
payload and checks rejection after a writer change. These are PostgreSQL
transactions outside the Raft message log. Transition routing has
its own switch below.

## Remote call transitions

Logic accepts join, heartbeat, reject, cancel, leave and end via msgtrans
operations 59 (regional) and 60 (standalone). Start Logic with `--reads`,
`PRIVCHAT_CALL_MUTATION_DATABASE_URL` and `PRIVCHAT_CALL_CONFIG` together.
The latter points to a JSON file containing the call section only.
For example, a peer-only deployment without TURN can use

```json
{"enabled":true,"peer":{"enabled":true,"allow_turn":false}}
```

Use matching transport and timeout settings on Msg and every serving Logic
process. For group calls configure `livekit_url`, `api_key_env` and
`api_secret_env` and provision the referenced credentials locally. For
TURN also configure the peer relay URLs and `turn_secret_env`. The
deployment owns these names. Managed RTC changes are validated under
the configuration lock and cannot redirect credential lookup. Neither
signing secrets nor provider configuration are supplied by callers.
The grant itself is sensitive, including in the existing command journal.
Do not log RPC bodies or SQL bind values. See `CALL_MUTATION_GRANTS` in
`scripts/directory_fixture.py` for the dedicated standalone role.

After provisioning Logic, enable `PRIVCHAT_REMOTE_CALL_MUTATIONS=1` on
the registered standalone writer or regional planner. A failed remote
request never retries through the local adapter. Retries reuse the
original command ID and payload. Logic checks membership, device ownership,
lease and contact policy before replaying a join grant. A second device
cannot take over the claim. Heartbeats and same-device SFU renewals
preserve the call version. Expiry can still commit when admission fails.
The state, effects and reply journal share a PostgreSQL transaction
fenced against writer changes. These commands do not enter the Raft log.
Media cleanup can use the independent effect worker described below.

## Writer lock diagnostics during soak

The routed run of f9c429b stopped after seven verified batches when
the coordinator could not confirm its PostgreSQL advisory lock. The
retained summary cannot distinguish loss of ownership from a failed
probe. This run failed acceptance. Subsequent runs retain a separate
allowlisted category for session contention, missing session, ownership
loss, I/O failure, query error or query timeout, without retaining database
error text. Session access and the query share the existing five-second
deadline. Any failed check still terminates the writer.

## Remote peer signalling

Configure the call mutation writer first. Set
`PRIVCHAT_CALL_PEER_DATABASE_URL` on Logic and enable `peer.enabled` in
its call configuration. Both pools must identify the same PostgreSQL
database as the directory and business writers. For the standalone role
see `CALL_PEER_GRANTS` in `scripts/directory_fixture.py`. Upgrade Logic
before setting `PRIVCHAT_REMOTE_CALL_PEER=1` on a registered standalone
Msg or regional planner. This switch covers both signal and events RPCs.
It is independent of the invitation and mutation switches. A failed
request never falls back to the local database.

Msg forwards the authenticated user and device over mTLS msgtrans with
the trace in metadata. Operations 61 (regional) and 62 (standalone)
carry an offer, answer, candidate or cursor query. Allow 64 KiB of SDP
plus 1 KiB for the internal envelope. ICE remains limited to 8 KiB.
The reply has a separate 5 MiB bound for the current negotiation, up to
512 journal entries. The directory snapshot size and other command
limits are unchanged.

Logic checks the active writer, RTC policy, direct membership, winning
device, lease and block list before replay or delivery. Control and peer
commands serialize on the same command identity. A retry of the original
signal returns its original sequence while its revision is live.
Authorized attempts consume the rate budget even on a rejected revision.
Reads exclude the caller's own events and return the journal head, which
can exceed the last visible event. Ending a peer call clears the events,
command records and rate counters in the terminal transaction. Keep SDP
and ICE out of logs, traces, timeline events and Raft. Do not enable
PostgreSQL bind parameter logging for these roles.

The directory fixture checks a 65,536-byte offer, concurrent replay,
device rejection, shared command IDs, cursor filtering, a 512-entry
journal and terminal cleanup on standalone and regional paths. The
first local integration execution returned "Logic deadline elapsed"
without identifying the operation. A rerun with additional test error
context passed without changing the RPC deadline. The original timeout
remains unattributed and is not evidence of a passed soak.

## Independent RTC configuration

Enable the call mutation configuration first. Supply
`PRIVCHAT_RTC_DATABASE_URL` to every Logic read listener. The dedicated
role needs the permissions in `RTC_WRITER_GRANTS` in
`scripts/directory_fixture.py`. It must point to the same database as
the business and directory writers. After provisioning Logic, enable
`PRIVCHAT_REMOTE_RTC=1` on registered standalone Msg or regional planners.
Keep call policy, credential references and environment provisioning
consistent across hosts. The embedded media worker resolves its own runtime and credentials.

Authenticated discovery and the existing service-key-only HTTP routes
use msgtrans operations 63 (regional) and 64 (standalone). The HTTP
adapter verifies the service key before decoding a change. The key never
travels to Logic. Logic authenticates the Msg principal and verifies the
active writer and lease. A public reply includes only the revision, cache
lifetime and allowlisted capabilities. It cannot carry administrative
settings. Credential values never enter the reply or settings row.
Only deployment-approved environment names can be applied. When managed
credentials cannot be resolved, public discovery fails closed while
administrators can retrieve the revision and repair the configuration.

With remote RTC enabled, authenticated `call/capabilities`, the enablement
check before remote call reads and the push registration check use Logic's
public runtime through operations 63 and 64. Provision Logic first. A
listener without the capabilities request or an unavailable directory
causes a service error without falling back to the Msg database. The
typed reply contains transport flags, participant limits and timeouts.
Push provider availability is checked separately. Authenticated session
owners may still unregister push tokens during an RTC configuration outage.
Embedded reads and media workers still require the local runtime.

An update takes the exclusive RTC configuration lock without waiting,
checks the expected revision and validates the proposed configuration.
Active calls or outstanding required effects block the change. A successful
update writes a fresh revision and the settings atomically. Read the
current revision after a conflict or transport failure. No local write
fallback occurs. The default embedded path uses the same transaction code.

## Directory grant timeout diagnostics

The direct soak of 20987a5 failed during batch 146 with channel snapshot
unavailable. The retained counters included a snapshot grant timeout and
the voters were still running. The old grant stage did not distinguish
pool acquisition from SQL execution. Subsequent runs record `grant_pool`
and `grant_query` separately under the original deadline. The summary
parser also accepts the earlier `grant` label. A timeout still rejects
the operation. These diagnostics do not establish the cause of that failure.

## Independent call effect worker

Apply migration 019 and configure the call mutation writer first. Give
each Logic read listener a `PRIVCHAT_CALL_EFFECT_DATABASE_URL` for the
same business database. See `CALL_EFFECT_GRANTS` in
`scripts/directory_fixture.py`. Set `PRIVCHAT_REMOTE_CALL_EFFECTS=1` on
registered Msg writers after upgrading Logic. With remote sweep also
enabled, the periodic loop no longer loads the embedded RTC runtime
before polling. Operations 65 (regional) and 66 (standalone) use the
existing authenticated msgtrans link with trace metadata. There is no
automatic fallback to embedded dispatch.

Msg triggers polling every two seconds. Logic locks a due row with
`FOR UPDATE SKIP LOCKED` and handles LiveKit cleanup directly. Cleanup
uses the deployment's credentials, disables redirects and has a three
second budget within the writer transaction. A success or Twirp
`not_found` completes the task. A bare HTTP 404 schedules a retry.
Configuration changes remain blocked while required media effects are
pending.

For state and history, Logic commits a random lease ID, the requesting
Msg boot UUID and a 45-second database-clock deadline before replying.
Msg limits dispatch to 25 seconds. It never holds the regional order
guard across a history proposal. State delivery asks Logic for the
current authorized snapshot for each recipient. A denied recipient is
skipped. A failed read retries the task. History retains the stable
`call-summary:<call_id>` deduplication key. Only a positive message ID
can complete a history claim, and the history link and completion commit
together. Explicit retry clears the claim and delays the next attempt by
five seconds. A lost reply or dead worker leaves the task eligible after
expiry. Late, duplicate, wrong-kind and stale writer acknowledgements
are rejected. Delivery is at least once. Clients reconcile duplicate
state notifications by call version.

The directory fixture exercises concurrent polling, forced lease expiry,
reclaim, stale completion, retry, history linking and cleanup through
a loopback Twirp receiver. The history acknowledgement fixture uses a
synthetic message ID. The separate standalone
directory preflight seeds an ended peer call on an existing direct channel.
It rejects the first history link in PostgreSQL after the real summary
commits, then kills Msg. The replacement must reclaim after lease expiry
with a different boot ID, link the same message and clear the lease.
The audit requires exactly one summary and an unchanged message ID and
PTS in the timeline and commit log. This tests the history worker, not
media negotiation. Full release acceptance remains pending.

## Batched partition ownership checks

In the four-group burst on 67d7f56, round two exceeded the 12-second
budget. The two slowest workers took 12.178 and 12.120 seconds. The run
reported one group 3 apply failure and one corresponding write RPC failure.
All three voters agreed on their applied prefixes and the durable check
found 400 messages. This evidence does not identify the cause of the delay.

For a multi-entry prefix with no partition transfer, Logic now checks
the distinct partition and epoch pairs under one ordered PostgreSQL
`FOR SHARE` query. A missing row, wrong owner or conflicting epoch rejects
the transaction. The cursor lock is acquired first. The route locks cover
all image writes and the cursor advance through commit. Entries still apply
in WAL order. Single-entry prefixes and batches containing a transfer keep
the ordered per-entry protocol so a check cannot reuse pre-transfer authority.

Local SQL microbenchmark, milliseconds per transaction including BEGIN
and COMMIT, two runs per cell in serial/batch/batch/serial order. One
pgbench client ran 300 prepared transactions per run on a Unix socket,
4096 routes, four owners, distinct partitions with owner zero, no competing
route updates. The statements used constant partition IDs. This omits
Rust decoding, parameter binding, business writes, network and Raft.

| Partitions | Individual queries | Batched query |
|---|---|---|
| 2 | 0.222, 0.174 | 0.147, 0.117 |
| 8 | 0.306, 0.269 | 0.119, 0.135 |
| 32 | 1.852, 2.166 | 0.243, 0.665 |

The burst and 24-hour gates still apply. Acceptance diagnostics distinguish
deadline, connection, missing row, cancellation, serialization, unique and
foreign key violations from other database errors without retaining SQL,
parameters or raw error text.

## Direct system notice retries

For `POST /api/service/system-messages/send-to-user`, use a stable
`dedup_key` for retries after a lost response. The key is scoped to the
effective sender and target user. The endpoint checks the key and parses
the message type before creating a Direct. The existing per-request
sender authorization and write-time admission checks still apply.

A matching retry returns the original message ID and creation time.
Reusing the key with different content, parsed message type or JSON
metadata returns HTTP 409. Comparison uses the stored message, so a
subsequent edit can also cause a conflict. A new intentional notification
needs its own key. Requests without a key have no retry guarantee.
Login notices and call summaries keep their independent retry policies.

The single-Msg and regional recovery fixtures check that no Direct exists
after invalid input, then require one persisted message, one deduplication
binding and a matching commit with the same PTS after replay and conflicts.
With `PRIVCHAT_LOOKUP_FAILURES` set, the failure report counts only the
sender, Direct and commit stages. It omits payloads, keys and raw errors.

A local run with the updated debug Msg and the afa7a9f release peers
passed the notice checks twice. The first run stopped later at File
publication checkpoint 2 with issuer exit 101. The repeat passed all
ten SDK phases, including the call history and File restart checks.
This mixed build is diagnostic evidence only. The original HTTP 500
and first File failure remain unexplained. Future File failures report
a bounded category or source line, without signed URLs.

## Message transaction ownership

`privchat_logic::message_commit` owns the PostgreSQL write set for new
messages and for timeline mutations. The embedded single-writer path uses
`standalone` to hold any system or assistant admission locks until commit.
The order of operations is unchanged. Claim the server deduplication key,
bind uploads in file ID order, allocate PTS, insert the message and media
references, advance the channel head, append the canonical event, snapshot
dispatch recipients and record the device claim. A duplicate device claim
rolls back the message savepoint before reading the original receipt on
the same connection. New messages, revokes and reactions share the same
PTS allocation statement.

Group profile changes can still pass their outer transaction to Logic so
a failed rename notice rolls back the profile and timeline together. In
regional mode Msg retains order and proposal control. The provisional
revoke or reaction transaction is discarded after Raft submission.
Projection still replays the committed image through the fenced writer.

The original model and repository imports re-export the Logic types.
The read-detail expiry policy and wire-to-database channel mapping have
one implementation. This extraction moves code into the Logic crate.
It does not yet move every transaction into the standalone Logic process.
The compatibility Msg still holds the application pool, and history reads
and legacy writes remain in the root repository.

### 单 Msg 的设备会话校验

认证后的 `sync/submit` 和传统发送路径都从服务端会话取得设备版本。单 Msg 在 PostgreSQL 消息事务内以 `FOR SHARE` 锁定发送者的设备行，核对有效状态、版本和登记设备，持锁到事务结束。幂等快路径也检查会话。登记冲突回滚保存点失败时直接返回错误，跨频道或频道类型不匹配的登记不能复用。内部无设备调用及系统、助手发送保留各自的授权路径。消息事务仍由 Msg 内嵌的 Logic 库执行。

本机隔离 PostgreSQL 与 Redis 下 74 项常规测试通过，另行执行设备策略和缺失撤回缓存恢复两项，均通过。原子写入测试覆盖失效版本、错误设备、停用后重试、相同登记重放和频道类型冲突。新编译的 Debug 单体和 Msg 配合已有 Release Gate、Logic、File 和 SDK，在单体和双 Gate、单 Msg、单 Logic、双 File 下各通过 10 个 SDK 阶段。这轮没有覆盖跨主机环境或持续负载下的会话撤销竞争。

### 独立 Logic 消息写入（单 Msg 灰度）

在已注册的单 Msg 上配置 `PRIVCHAT_REMOTE_CHANNELS=1` 后，可显式启用 `PRIVCHAT_REMOTE_MESSAGE_COMMIT=1`。独立 Logic 以 `--reads` 启动，在已有频道写入配置之外为消息事务提供 `PRIVCHAT_MESSAGE_COMMIT_DATABASE_URL`，必须指向同一个应用数据库。该开关默认关闭，禁止对 Raft 集群启用。

Msg 使用 msgtrans 命令 67，traceId 由 metadata 传输。请求与回复各限 1 MiB，标准事件采用 FlatBuffers。Logic 在原有写入租约保护下执行设备或发送者检查、消息与 PTS、附件、幂等登记、投递快照和 outbox 事务，提交前再次核实写者与租约。超时或丢回复时结果未知，禁止自动切回本地写库。调用方重试必须保留原有幂等键。外层事务中的群操作、其他业务读写和 Raft 提案路径仍保留原有实现。

本机以两个 Gate、一个 Msg、一个 Logic 和两个 File 跑通 SDK 联调。测试用 PostgreSQL 触发器约束客户端幂等登记的写入角色与应用名。撤销 Logic 的 outbox 插入权限后，发送失败，消息、频道头、PTS、提交日志和幂等记录均无残留。恢复权限并用原键重试，返回同一条消息。该演练覆盖单 Msg，不能证明 Raft 切主安全。

四服务短压测可运行 `bash scripts/gate-msg-e2e.sh split --capacity group --groups 2 --group-rounds 2`。每批按频道与 PTS 范围比对消息、提交、投递和已接受的幂等记录。开发构建混用 Debug Msg/Logic 和 Release Gate/File 期间，有一次两组共 400 条消息、3,200 条接收记录核对成功，但其中一组 P99 达 1,118.523 ms，超出门槛。另一次有发送进程在第一批完成前退出。容量和长稳验收均未通过，不能据此估算生产吞吐。

移除测试角色的全量 SQL 记录后，一次相同规模的复测通过。两个群 P99 分别为 669.882 和 593.298 ms，共 28.19 条消息/秒，逐条核对 400 条幂等记录和 3,200 条接收记录。同机内嵌对照为 47.17 条消息/秒。两轮串行运行，共享主机负载波动，拆分组还有专用角色、触发器和额外校验，不能把差异全归因于服务间通信。此次成功未复现首批退出，原因仍待定位。正式验收还需要同版本 Release、可比的审计开销、重复采样与 24 小时长稳。

### 单 Msg 的 PostgreSQL 消息事务

新消息先准备正文和元数据，再用 PostgreSQL 数据修改 CTE 完成 PTS 自增和消息插入。读取并锁定频道后，用另一条语句插入 outbox 并从其 RETURNING 结果生成收件人。两处合计减少两次客户端往返。原有事务、保存点、写者保护、成员快照和幂等冲突回滚规则不变。Raft 投影路径的吞吐需单独验证。

对照使用 PostgreSQL 19 与 pgbench prepared 模式，8 个连接、2 个工作线程、同一频道、12 名收件人。每轮清空测试表，每个连接执行 150 笔事务，顺序为旧、新、新、旧、旧、新。简化表保留频道 PTS 主键、消息频道与 PTS 唯一约束、收件人到 outbox 的外键。每轮核对 1,200 个不同 PTS、1,200 条 outbox 和 14,400 条收件人记录。仅测上述四条或两条 SQL 加事务提交，不含完整服务端鉴权、频道头、Commit Log、网络协议和 SDK。

| 条件 | 旧 SQL 三轮 TPS | 新 SQL 三轮 TPS |
| --- | --- | --- |
| 本机 Unix socket | 845、699、381 | 647、857、654 |
| 每条业务 SQL 后用 pgbench 额外等待 500 微秒 | 201、200、211 | 347、306、292 |

无额外等待时波动过大，无法确认本机收益。增加等待只模拟每次往返的固定开销，不能代替跨主机实测。正式门槛仍以相同 Release 构建的端到端对照和长稳结果为准。

### 管理端入群公告

按 `privchat-docs` 提交 `7bc0243` 的 SERVER_CRATE_SPLIT_SPEC v0.2，管理端添加群成员与系统公告共用提交边界。已移除两处直接插入零 PTS 消息的管理端仓储方法。单 Msg 在内嵌 Logic 的组合事务里执行成员变更和公告，独立 Logic 的单消息 RPC 不接管这个外层事务。Raft 以频道为分区提交一条 `GroupJoinNotice`，投影器先写成员再核对接收集合并持久化事件。响应返回消息 ID。已有活跃成员再次添加时仍返回校验失败。

升级时先停止写入并核对投影和投票节点水位，再统一替换 Msg 投票节点和 Logic 投影器。旧程序无法识别新增日志标签。出现该记录后禁止直接用旧二进制打开相关 WAL，须保留可读取组合日志的恢复程序。

本机隔离 PostgreSQL 验证了 outbox 写失败回滚、并发重复添加、序列化重放和四种无效记录拒绝。双 Raft 组、三投票节点全量重启用例核对各节点恰有一条组合记录、六份 WAL 前缀和恢复后的公告、频道头与收件人，随后验证新写入。该轮使用 Debug Msg 和 Release Gate、SDK，不能替代完整 Release 验收或旧 PostgreSQL 备份追平演练。

上一轮 `3a86615` 的混合构建完成单体与四服务各 10 个 SDK 阶段。四服务两组并发复测核对 400 条消息和 3,200 条接收记录，吞吐 41.04 条/秒，P99 分别为 469.269、409.527 ms。未做同负载配对，不能由此前的 28.19 条/秒推算优化比例。

`eea80e3` 的本机四服务联调通过 10 个 SDK 阶段。管理端加群的 HTTP 响应与 PostgreSQL 中的消息 ID、频道头、公告模板、加入者、PTS 和全部活跃收件人逐项匹配，共核对 13 个频道的消息头。该轮使用 Debug Msg/Logic，Release Gate/File 和 SDK。

### Msg 调用 Logic 的前台并发控制

旧版 `5288ca1` 的远程投影突发测试 6 轮中有 2 轮失败。单组首轮记录到 4 次回执请求和 5 次其他请求在 Logic 入口被拒。四组末轮未受阻发送者耗时 13.11–13.29 秒，超过 12 秒，未观察到相同的拒绝记录。两者需分别验证。

每个服务中的 Msg 通过共享的前台额度限制同时在途的 Logic 业务请求为 16，最多再允许 16 个在本地等待。等待发生在编码和获取共享连接许可之前。出队后复核注册租约，调用和重试只使用原有截止时间的剩余部分。投递查询和通知沿用独立额度。Logic 仍执行自己的准入检查，多个 Msg、换主或已超时但仍执行中的请求依然可能触发拒绝。

压测时可通过 `PRIVCHAT_SUBMIT_TIMING` 或 `PRIVCHAT_LOOKUP_FAILURES` 观察 `msg_foreground_failure` 的 `refused` 与 `deadline`。前者表示本地等待额度用尽，后者表示等候超时。与 Logic 入口拒绝分开统计。仍须按原门槛运行单组和四组各三轮，未验证前不能据此宣称吞吐提升。

### 独立 Logic 接管管理端入群

按照 `privchat-docs` 的 INTERNAL_SERVICE_PROTOCOL_SPEC v0.6（含 `3530894`），管理端入群使用 msgtrans 的 68、69 两个方法。Msg 完成管理 API 鉴权、内置保留 ID 检查和消息 ID 分配。Logic 从事务内的用户记录读取显示名、核定系统用户禁入、处理活跃成员重复请求，并冻结成员变更后的公告及接收集合。Msg 不再为这个接口单独读用户表。调用失败不会转为本地写入。

- 单 Msg 开启 `PRIVCHAT_REMOTE_MESSAGE_COMMIT=1` 时，68 使用已有消息事务写者及租约校验。升级前给该角色补齐用户显示名查询、成员关系和区间写入、群人数与成员版本更新、用户频道初始化及相关序列权限。测试最小权限见 `scripts/directory_fixture.py` 的 `MESSAGE_COMMIT_GRANTS`，其中触发器仅用于隔离验收。
- 开启远程成员规划的 Raft 部署使用 69。Logic 在保存点内生成完整日志，回滚后预演投影，再回滚外层事务。序列允许前进，业务数据仅由已提交日志的投影器写入。Msg 校验频道、用户、消息 ID 和日志内容后才能提交。未启用远程规划或提交时，单体和双进程复用同一套 Logic 函数。
- 方法 68、69 要求两端一起升级。响应上限为 1 MiB，超限直接失败，禁止截断收件人列表。

本机功能验收使用本轮调试版 Msg、Logic 和单体，配合既有发布版 Gate、File、SDK。两组各三票的内嵌路径通过全员冷重启和原提交核验。独立 Logic 路径在多数派提交、投影尚未完成时强杀 Leader，丢回执重试保留同一消息 ID 且只有一条提交。切主后另做管理入群，数据库序列记录两次预演，最终仅保留独立投影器的一条公告，接收集合与入群后的活跃成员一致。该测试不衡量发布版吞吐或 24 小时稳定性。

单 Msg 独立 Logic 定向测试在撤销发件箱 INSERT 后，核对 PostgreSQL 记录的写者和拒绝访问的表，确认成员、版本、PTS、消息及提交记录不变。恢复权限再请求成功，核对公告和接收人。隔离环境的 direct_changes 触发器也会审计群频道参与者和用户频道的 INSERT，该审计表仅在测试中授权。

### 管理端消息统计

对应内部协议 v0.7（privchat-docs 的 d832425）。GET /api/service/stats/messages 和概览中的消息总数先经过 Msg 服务鉴权和区域投影屏障，再复用 Logic 的同一条 PostgreSQL 聚合查询。四个计数包含软删除行，沿用今天 UTC 零点以及该零点前 7、30 天的下界。独立部署先向管理读取角色授予消息表 created_at 列的 SELECT 权限，再升级 Logic，最后升级 Msg。未配置专用管理读库时，独立规划服务沿用规划库。远程读取失败不回退到 Msg 本地连接。单体或内嵌 Logic 直接调用相同函数。

SQL 将 UTC 边界物化为一行，避免在每条记录上重复计算。隔离 PostgreSQL 临时表包含 25 万条按分钟生成的时间戳和 6 条边界记录。EXPLAIN ANALYZE 关闭逐节点计时后，后两轮原四条查询耗时之和为 33.5、31.3 ms，物化边界的单语句为 19.4、19.6 ms。测试表只有一列，没有生产分区和并发写入，数据仅用于比较查询计划。精确总数仍需要扫描历史数据，部署时应按实际规模检查管理读取超时和对消息吞吐的影响。

本机验证使用调试版单体、Msg、Logic 和已有发布版 Gate、File、SDK。单体 3 个 SDK 阶段、四服务 10 个 SDK 阶段、双组内嵌路径冷重启、独立 Logic 切主回归均通过。单 Msg 撤销管理读角色的 created_at 权限后接口返回 500，恢复授权后成功。独立投影模式在切主和管理员入群后再次读取，按 UTC 日期独立计算的四项结果与接口一致。边界测试用隔离连接的临时表和非 UTC 会话验证零点前后。以上均为功能验证。

### 历史统计与在线消息的并发隔离

按内部协议补充条款 ef08052，两个管理入口共用一个进程级统计名额，在投影屏障前尝试获取。并发请求返回 HTTP 429。独立 Msg 使用单独的 msgtrans 连接槽，沿用租约、traceId、传输总上限及单次尝试，统计超时不淘汰策略检查的连接。独立 Logic 单独限制一条统计，不占消息检查和投递的并发名额。Msg 等待上限为 4.5 秒，Logic 为 4 秒。

启用管理读取或远程规划的每个 Logic 实例需要额外预留一个 PostgreSQL 连接。专用连接池从相同 URL 派生，启动时核对数据库及 created_at 列权限。每次新建连接都校验主库身份、设置只读，statement_timeout 取原有非零限制与 3500 毫秒中的较小值。嵌入模式复用原有应用池。历史表过大时仍可能超时，不会返回部分计数或改读滞后副本。

首次双组崩溃回归暴露出新连接槽仍以已停用的首地址启动。按 c3bd463 修订，获取连接失败后可在同一截止时间内尝试一个备用地址，每次校验原租约。发送开始后的网络错误、拒绝或超时都不会触发统计重发。复测先替换 Logic，再强杀 Msg Leader，首次管理统计匹配 PostgreSQL，三票的双组前缀一致。单体三个 SDK 阶段也通过。

四服务单 Msg 的 10 个 SDK 阶段通过。隔离测试库仅对管理读角色加入 8 秒延迟。统计执行期间，重复请求返回 429，授权列表查询成功，新消息在慢扫描结束前提交。统计超时后检查无遗留休眠查询，恢复策略后四项计数正确。单连接测试验证替换连接后原有 257 毫秒限制仍生效，未配置或原限制较宽时为 3500 毫秒。此次联调使用调试版单体、Msg、Logic 与已有发布版 Gate、File、SDK，仅覆盖本机功能。

### P1-18 客户端重试记录维护与消息仓库写入边界

内部协议 v0.8（4e141d7、4833f92）。在更新 Logic 前，给独立单 Msg 的消息写者及区域规划角色授予 privchat_message_dedup 的 DELETE 和 UPDATE(created_at) 权限。后者供 PostgreSQL 的行锁检查，任务不会更新列。上述角色还需保留已有查询、写者身份和租约校验权限。升级顺序为数据库授权、Logic、Msg。滚动期间旧 Msg 仍使用旧清理范围，升级前应停止旧清理者，避免过期业务键被误删。

- 71 用独立消息写者，72 用已恢复的当前区域协调者和规划池。过期清理只接受当前 Msg 的租约。提交前复核，拒绝时回滚。远程端口未就绪时等待，失败后不切回本地。内嵌部署直接调用 Logic 的相同 SQL。
- 每小时最多 20 批，每批最多 10,000 行，按创建时间选择并跳过其他事务持锁的行。与原有按例外前缀排除的规则相比，现在只有早于数据库当前时间 7 天的 client: 键会过期。不会清理区域客户端登记、业务幂等键或消息表。业务键保留时间可能增加，需要单独评估容量。
- 源码兼容性变化。移除 MessageRepository 的 create、create_with_dedup_key、update、delete。这些旧入口能绕过 PTS、提交日志及投递事务。服务端写新消息使用 create_message_and_commit_atomic 或已鉴权的业务发送入口，撤回经现有时间线事件路径。仓内没有外部调用这些旧方法的代码。保留原路径的 MESSAGE_DEDUP_RETENTION_SQL 导出用于迁移测试。启动参数、客户端协议不变。

1555a5a 补充了清理启动条件。带从节点转发、连接池及 PostgreSQL 提升的一次试跑未取得删除证据，原构建复测未复现，无法从该次日志判定具体原因。现在需要目录对当前租约的续期响应确认 Serving 位，仅有本地就绪或 Follower 转发资格不够。连接失败可在发送前按原截止时间改拨一个备用地址，已发出的请求禁止重发。

隔离 PostgreSQL 上用 10,001 条过期客户端记录验证了两批删除和截止时间边界。写者测试验证跳过持锁的键、保留业务键以及租约撤销后回滚。调试版 Msg、Logic 配合发布版 Gate、File、SDK 的双组测试中，普通 Leader 强杀、叠加 PostgreSQL 提升、再叠加从节点转发与连接池三种场景，丢回执后恢复同一消息 ID 并完成读对账分别耗时 27.858、17.797、13.789 秒。接任后的清理都有独立 Logic 写者证据。审计逐次验证恢复后与新增入群消息后的三票前缀，要求两个组均无回退且至少一组推进。这些本机测试不能证明发布版容量或 24 小时稳定性。

单体 3 个 SDK 阶段及多 Gate、单 Msg、单 Logic、双 File 的 10 个 SDK 阶段通过。从节点转发组合再次复测耗时 22.300 秒，三票应用前缀对齐至 [54, 17]，接任后清理通过。

### Logic 消息读取与提交游标

按 S2 将按消息 ID、频道 PTS、去重键、消息所属频道、时间分页和管理端游标分页的 SQL 收到 privchat_logic::message_read。兼容仓库仍调用进程内 Logic，权限及 Raft 读取屏障由上层负责。尚未迁移到独立 Logic 的 RPC。Rust MessageRepository 的 find_by_pts(&Uuid, pts) 改为 find_by_channel_pts(channel_id: u64, pts)。原查询把 UUID 绑定到 bigint 发送者字段，且同一发送者的不同频道可能有相同 PTS。仓内无旧调用方，外部 Rust 实现及调用需同步调整，客户端协议不变。

管理端按消息 ID 找锚点、检测已提交内容缺口和读取结果共用一条 SQL 的快照。只在候选页范围内核验提交记录，投影的消息 ID 和 PTS 必须同时匹配。缺锚点仍报错，空页和缺口前的有效前缀仍可返回。隔离 PostgreSQL 的简化索引表插入十万条消息，删除 PTS 17，从 10 后取 10 条，返回 6 条。首版反连接顺扫 99,999 行，改用候选页匹配后普通及强制通用计划均按索引读取 1 行锚点、10 行候选及 11 行提交。该实验不代表生产分区表耗时。真实迁移库的 assistant_direct_test 9 项和消息仓库及服务测试 16 项通过。

### Phase 3 single-region publication recovery checkpoint

File publication now evicts a timed-out or transport-failed connection only
when it still owns the cached slot. The upload driver distinguishes authorization,
key and signing failures without printing download URLs or keys. Local checks
passed (47 internal, 8 upload with 6 ignored, 112 Python checks). The mixed
debug Msg/File/issuer and release Gate/Logic/SDK restart drill failed at
checkpoint 2 with `owner_download_signing`. This does not establish the cause
of the signing failure or qualify the release for a 24-hour run.

### Single-region Msg route guards and series receipts

The repeat of the File recovery drill above passed, including signing and
range reads for three objects. The prior intermittent signing failure remains
open. These two mixed-build runs do not qualify a frozen release.

The Msg library now owns the frozen-route read guard and channel series
outcome. The compatibility binary still validates business images and sends
one call for the entire batch. It sizes the claim sets, rows, reply channels
and reservations from the validated batch length. The reducer consumes
already-submitted replies in order without a join buffer or a result vector.
It drains even after an ambiguous answer under the existing six-second
deadline. Only rejection of every entry is a definite refusal. A missing
reply, mixed result, zero, gap or index overflow leaves the outcome unknown.

The sender still coalesces at most two waiting messages. The receiver
accepts two through eight. The standalone library tests cover reverse
completion across that range. With eight replies and the first index
delayed, a counting waker observed zero wakes for the seven later replies
and one for the first. This is a scheduler check, not a throughput measurement.

### Remote projection client boundary

The Msg binary now uses the internal directory-link client and remote
bootstrap directly. The projection client accepts a serializable journal
image. Logic decodes the concrete Image and retains the PG writer marker,
binding checks, transaction and recovery SQL. The writer adapter derives
the identity from Remote. Existing Rust import paths remain re-exported.
The normal internal directory-link dependency tree contains no application
crate or SQL driver. This does not remove the binary's embedded ChatServer,
local projection or business image dependencies.

Isolated checks passed for the internal library (49), Msg projection (4
regular and both opt-in PostgreSQL cases), and the two-process Logic
directory fixture including bootstrap, cursor probes and writer changes.
A separate, earlier frozen build failed during owner download after File
restart. Its coarse error category does not identify the failed operation.

### Private File signer discovery after restart

A registered replacement may still be absent from the caller's local
discovery snapshot. A missing configured private signer now waits for local
refresh notifications before sending, bounded by the original four-second
signing deadline and the caller lease. Revocation wakes waiters. An identity
change aborts the wait. Matching still requires the original storage source.
Shared signing, the RPC retry policy and publication rules are unchanged.

Local checks passed for internal transport (51), upload tests (8), and the
five opt-in File listener cases. Two fresh standalone multi-process drills
ran the remaining coordinator fixture. Both resumed the original session
after SIGKILL, published and claimed three objects, and verified signed HTTPS
and range reads. The drills used current debug Msg, File and issuer with
earlier release Gate, Logic and SDK. They do not prove the historical failure
was solely discovery lag or qualify a same-revision release.

### Single-region WAL page reads under concurrent catch-up

The standalone Msg library owns the per-group cache. Only identical
(channel, route epoch, projected start, applied end, after) pages can share
a fill. The blocking reader retains its permit while waiting up to 10 ms
within the existing page timeout. Signal handles per fill are bounded by
the group reader limit. The shared object is the byte-charged page. Each
request keeps its own quorum and permission checks. On timeout, failed
fill or bypass the follower can perform its own bounded read. The Raft
pressure path still only tries the lock.

Local comparison against f19ff66 used eight synchronized threads and 100
successive cold keys, one channel per round, with a synthetic 2 ms read
returning one channel-tagged row. Both runs per version verified all 800
responses. The previous cache invoked the loader 800 times per run and the
new cache 100 times. This measures duplicate calls only. Real disk latency,
sender throughput and client tail latency require the release workload.

Final no-default-features Msg library run passed 52 tests. The binary's
difference, disk and route filters passed 38, including checkpoint eviction,
index rebuild and the legacy WAL fixture. The release-only wire benchmark
and the separate disposable-volume ENOSPC drill were not run in these suites.

### Bounded positional reads for the unprojected suffix

The standalone Msg library owns the applied-prefix barrier, pending PTS
range, timeline pinning and page reader. The binary still validates the
business image and checks channel and PTS. A page pins at most 32 records
and releases the index lock before I/O. It reserves all selected payloads
against the two MiB limit before using spare bytes for adjacent frame gaps.
It cannot join across different pinned file descriptors or intervening
entries. The old format, checkpoint replacement and page cursor are unchanged.

A temporary WAL with 32 adjacent entries (256 bytes of data each) needed
one positional read call with room for 31 frame gaps, 31 calls with room
for one gap and 32 with no slack. The returned entries were identical.
Separate tests split reads at skipped records and descriptor changes, and
rejected a corrupted middle payload, mismatched index and mismatched term.
These are application-level read counts, not device IOPS or sender latency.

Local validation passed 55 standalone library tests and 44 binary tests
covering difference, disk, routes and WAL. The opt-in disk-full case also
passed separately on a disposable 32 MiB volume. With 217088 bytes free,
the append failed after a partial write. Reopen recovered index 1 and a
later append resumed at index 2. The release wire microbenchmark was skipped.
Server normal and build dependency trees for this checkout and the earlier
frozen build contained no SQLite driver. The SDK build uses rusqlite.

### Message write checks across lagging groups

The standalone Msg library now decodes the V1 and Delivered subset of
the existing WAL for catch-up and speculative write checks. Unsupported
business records still require projection. Logic and Msg share the Event
scope and delivery validation rules. The compatibility runtime retains
the quorum read, route guard, admission and fallback to projected state.

A write check reserves reader permits without waiting and pins all lagging
ranges before the first file read. The total window is 64 entries and
one MiB across groups, with at most 32 entries per page. Only unused bytes
pay for adjacent frame gaps. After reading every group, the checker
revalidates each tip and the owning timeline index before returning claims.
This is not an atomic snapshot across groups. Existing commit guards remain
necessary.

Separate temporary WAL directories exercised duplicate sender claims,
insufficient aggregate bytes before I/O and a first-group append during
the second group's read. A 64-entry test verified both pages and their
receipts. Local runs passed 55 standalone library cases, 50 binary cases
and 8 additional receipt and batch cases. The release wire benchmark,
disk-full and two PostgreSQL-specific cases were excluded from this run.
No end-to-end throughput gain is asserted.

### Channel series validation and scoped ingress generations

The standalone Msg library now validates the serialized series, retaining
decoded device strings for duplicate checks. A verified series marks its
channel and all sender stripes in one generation update. A system sender
or unproven claim keeps the global fence. Only a successful contiguous
receipt sequence or a definitive refusal of every item resolves the marks.
Unrelated messages remain eligible for the existing one-shot read check.
Global quiet checks, policy changes and projection barriers still apply.

Local checks passed 57 library and 30 binary cases, including hash
collisions, overlapping proposals, cancellation after handoff and partial
receipts. The release wire comparison and an opt-in PG projection case
were skipped. Channel batching remains opt-in via PRIVCHAT_RAFT_CHANNEL_BATCH.
The default release workload disables it, so these tests establish no
default throughput gain.

### Default V1 submission to the Msg coordinator

The non-batched in-process submit path builds one MessageProposal from a
validated event. Its private fields bind channel, optional sender scope
and serialized V1. Multi-group routing no longer parses its own outbound
JSON to rediscover the partition. Single-group typed sends can now mark
the same scoped generations without looking up a directory. Opaque bytes
and non-V1 operations retain their previous paths. The shard receiver,
WAL replay and projection still validate records independently.

The actual queue test compared both topologies against the previous V1
bytes and checked route locking, generation invalidation, the size limit
and a malformed event. Local runs passed 57 Msg library, 34 Msg binary
and 6 application cases. An isolated PostgreSQL rerun passed the series
prefix retry, missing projection receipt and old-term sequence tests.
The release wire comparison was not run. This removes one multi-group
decode and does not establish an end-to-end latency or throughput ratio.

### Phase 3 history search

The Msg handler authenticates, rate limits and waits for the regional
projection barrier. Logic handles tokenization, membership filtering and
snippet generation for embedded and remote reads. The leased msgtrans
request uses selector 73 and the historical lookup connection, with no
local database fallback on remote refusal. Both sides need this selector.

An isolated PostgreSQL run passed 51 internal tests, 5 history/search
tests and the directory role and lease integration test. The latter compares
local and remote snippets, checks a cursor and membership withdrawal, and
rejects malformed input and a Gate caller. This does not exercise a full SDK
search during failover or establish a throughput ratio.

### Phase 3 history pages and context

Msg and Logic need selector 74 together. The leased history connection
serves both older pages and anchor windows. One SQL snapshot covers active
membership, the channel-bound cursor, both windows and the channel head.
The legacy message ID cursor uses strict (created_at, message_id) order.
A missing cursor fails closed. Replies above 1 MiB fail instead of claiming
the end of history. The typed PTS cursor rollout is still separate.

The isolated run passed 51 internal tests, 6 history/search tests and the
directory role and lease integration case. A separate transactional SQL
check generated 100,000 IDs with timestamps grouped by integer division
by 37. All 1,000 descending pages matched the expected IDs and lookahead
at page size 100. This check bypassed SDK and transport. The earlier
release soak does not cover this revision.

### Single and batched channel PTS

Standalone Msg and the monolith use the same visible head set query as
regional Msg. The application sorts and deduplicates valid keys once and
reconstructs visible results in request order. Only regional Msg merges
WAL heads under the membership guard. Room has no durable PTS. Standalone
Logic now checks column access at startup. Apply the following read grants
to the configured channel role before upgrading Logic and then Msg.

```sql
GRANT SELECT(channel_id,current_pts) ON privchat_channel_pts TO channel_writer;
GRANT SELECT(server_latest_message_pts,server_latest_message_id) ON privchat_channels TO channel_writer;
GRANT SELECT(message_id,channel_id,sender_id,pts,message_type,content,metadata,reply_to_message_id,
             created_at,deleted,revoked,revoked_at,revoked_by) ON privchat_messages TO channel_writer;
```

The local PostgreSQL check used one psql session, one warmup and ten paired
samples alternating order, with a direct-channel fixture and prepared
statements. The old baseline reads counters only, one statement per ID.
The new statement also filters membership. Median elapsed milliseconds
include local psql round trips and exclude SDK, Gate, Msg and Raft.

| Channels | Individual counter reads | Visible set |
| ---: | ---: | ---: |
| 1 | 0.086 | 0.176 |
| 32 | 0.970 | 0.144 |
| 256 | 16.198 | 0.942 |

The internal suite passed 51 tests, the sync and visibility subset passed
8, and the remote directory fixture passed with over 2048 keys, withdrawal
and role rejection. A separate restricted-role SQL check executed both
heads and history without message INSERT or local_message_id SELECT.
Full standalone SDK acceptance with these grants is pending.

### SDK history evidence across Gate and Logic

Use privchat-sdk ac24627 or later with this runner. The accounts example
checks the sender's accepted ID and PTS against a mixed-visibility batch,
a history page with a paired head, a zero-width anchor and a matching
search snippet. The harness also requires fresh PostgreSQL executions
under logic-channels. SDK output alone cannot establish which service
performed the reads.

A local debug run of two Gates, one standalone Msg, one Logic and two File
nodes passed all ten SDK phases and verified thirteen channel heads and
counts. It also completed the File owner kill and resume scenario. The
Python fixture, audit, runner and capacity outcome suites passed 113 tests.
The three remote Raft recovery variants additionally require that the SDK
repeat the window and search checks after a lost ACK and coordinator
replacement, with fresh logic-planner reads. Those variants and the full
release soak still require verification on this revision.

### Authorized SDK differences through Logic

Upgrade the Logic database grants first. Apply the column grant below to
the planner role used for channel reads. Deploy Logic with selector 75
before upgrading Msg. A remote read failure never falls back to Msg SQL.

```sql
GRANT SELECT(id,pts,server_msg_id,local_message_id,channel_id,channel_type,
             message_type,content,server_timestamp,sender_id,sender_username,
             created_at,event_schema_version,canonical_event)
ON privchat_commit_log TO channel_writer;
```

Logic checks visibility, the projected head and retained history in one
PostgreSQL statement. Msg supplies up to 32 applied WAL events within a
2 MiB budget. Matching projected events collapse into one result. Conflicts
and internal gaps fail the read. The SDK accounts example compares the
returned difference with the send receipt and checks the head again after
coordinator replacement.

Remote Logic tests exercised a 1.1 MB suffix, overlapping projections,
conflicts, missing events and caller role checks. The Python suites passed
113 tests. Release failover, concurrent throughput and both 24-hour runs
still require validation on this revision.

The local debug run with SDK 162e366, two Gates, one standalone Msg,
one Logic and two File processes passed ten SDK phases and checked
13 channel heads and message counts. Signed range reads and upload
session recovery after SIGKILL also passed.

### Single-region Msg batching and read barriers

The standalone Msg library owns admission windows for foreground and
delivery batches, coordinator and shard ReadIndex retries, projection
waits and their measurements. A single group can await its own quorum
without allocating a join set. Projection waits check the current
watermark before cloning a watch receiver. An unmet target still requires
the exact group's progress and fails if the projector stops.

The dependency check and its six fixture tests passed. With default
features disabled, 73 library tests passed and the release-only wire
benchmark was skipped. This covers the batch deadlines and a fresh
quorum round for each consecutive read. The default Msg executable still
uses the server compatibility assembly for ChatServer and local startup.
These checks do not establish release throughput or 24-hour stability.

The Msg binary suite passed 112 tests with five fixture-specific skips.
Comparing passing test names against c5b474c retained all 184 cases
across the two suites and added the single-group quorum and projection test.

### Write admission and WAL pressure

The Msg library now checks the projection backlog, retained index budget,
disk reserve and per-batch byte limits. A rejected channel series leaves
capacity for the next independent proposal. Pausing writes still permits
ReadIndex requests. Admission and periodic sampling each obtain the WAL
tail and byte count under one read lock. Admission grants no capacity to
a projector behind the checkpoint or ahead of local apply.

The standalone library passed 80 tests including the previous WAL fixture,
a rejected series followed by a write and a read, and a paused writer
with a read pending. The server dependency check passed.
The binary passed 107 tests. Across both suites all 185 passing test
names from ca95110 were retained, with two new admission tests. Six
fixture or benchmark tests were skipped. End-to-end performance still
requires release acceptance.

### Raft voter runtime

The Msg library now constructs voters and runs the Ready loop, bounded
parallel WAL workers, membership changes, archive publication and shard
forwarding. Its image inspector is supplied by the caller. The compatibility
executable still supplies the production business image, RPC runtime and
startup wiring. The instrumented executable uses the same voter source
with the fault-enabled WAL.

The standalone three-voter test uses in-process transport and real WAL
files. It verifies that a local append alone cannot advance apply. After
replication it closes all three stores before the deferred marker flush,
checks the raw record in each reopened log, elects a different voter and
checks the recovered timeline and applied prefix on all three. The first
test draft expected apply to recover immediately on open. That assumption
failed because replayable markers can lag durable records.

The standalone library suite passed 82 tests with one ignored. The Msg
executable suite passed 107 with five ignored. The production code path
also linked in the dev profile without test instrumentation.

### Directory preflight on 2c2e3cc

Profile phase3-20261231224710 passed monolith and split metadata integration.
The first directory run exceeded the Logic deadline while reading a full
peer event journal. Three diagnostic reruns of the same frozen executable
passed both directory cases in 15.35, 15.66 and 16.34 seconds respectively.
These times cover both cases, not the individual RPC. The 500 ms RPC budget
was unchanged. The original preflight remains failed and the cause of the
intermittent timeout remains open.

### Logic peer journal reads

The query keeps the first live sequence and offer metadata visible in
one PostgreSQL snapshot, including events hidden from the caller. It
returns payloads only for new events from the other participant in the
current revision. The response takes ownership of these strings.

On a temporary table with 512 live events of 8,100 bytes each, executing
the store query and summing octet_length(payload) returned 4,147,200 bytes
for a full read, 8,100 after sequence 511 and zero for a sender reading
its own events or a different revision. All four results retained 512
metadata rows. This measures projected payload bytes only. It does not
establish a latency improvement for a full read or resolve the earlier
directory timeout.

The Logic library suite passed 40 cases with eight ignored. The separate
two-process directory test passed on a disposable PostgreSQL instance,
including the full journal, a one-event tail with exact payload comparison
and an empty sender-only tail advancing the cursor to 512.

### Raft queue admission and dispatch

The application loop now supplies a command receiver, the local voters
and projection positions to the Msg library. The library owns admission,
the bounded last pass over queued requests at the deadline and dispatch
to each eligible group. No changes to the 32-call cap, grouping windows,
receipt deadlines, ACK contract or on-disk format.

Partial dispatch uses Vec::extract_if to retain future receipts in place.
Receipt counting and queue timing now share a single traversal. The FIFO
test interleaves two groups and checks both releases independently. The
three-voter test goes through the actual admission queue and verifies that
the reply stays pending after the local append and resolves to the committed
index after replication, before closing and reopening the native logs.
These tests do not establish a throughput gain.

With default features disabled, the Msg library passed 83 tests with one
ignored. The compatibility executable passed 107 with five ignored and
linked without test instrumentation in the dev profile.

### Proposal routing and read barriers

The Msg library now owns voter election lookup, ingress route correction,
proposal reservation, typed message routing, channel series admission and
the projection barriers for reads, receipt policy and delivery. The binary
still decodes generic business images and supplies the read observation hook.
Single-group full and policy barriers pass the target as a stack slice,
avoiding the temporary position vector. Multi-group reads retain concurrent
ReadIndex requests and the original ordered projection checks.

A library test admits writes to two partitions, confirms the second first
and drops the first reply. It checks each epoch, route lock lifetime and the
remaining generation fence for the unconfirmed write. Another test supplies
ReadIndex 9 with a policy prefix of 4. At projection 4 the policy read
completes while the full barrier remains pending until projection 9.

The standalone suite passed 86 cases with one ignored. The executable
passed 106 with five ignored. The directory correction test moved from
the executable to the standalone suite. The dev executable linked before
the final test-only import cleanup.

### Reading the applied WAL before projection

The standalone Msg library now serves pending channel heads, difference
pages and sender claim checks. The executable passes its quorum readers,
per-group caches, WAL paths, route locks and timing hook. Fault tests use
the same source against the instrumented WAL. Reservation limits, retry
deadlines and fallback to a continuous projected prefix remain unchanged.

A write check that needs a blocking read now takes ownership of paths and
cache handles for lagging groups only, after acquiring the reader permit.
It still checks every group's read position and permission floor. A new
two-group contention test exhausts reader permits and advances the second
projection first. The sender check remains pending until both catch up.

The standalone library passed 87 tests and the executable passed 107,
including the same contention case against both WAL builds. Three more
executable cases ran explicitly on disposable PostgreSQL and passed:
lost projection receipt, retired device sequence rollback and fencing,
and projection ahead of all three local apply markers. The wire benchmark,
full-volume fixture and membership subprocess were outside this run.
The dev executable linked before restricting the BTreeMap import to tests.

### Remote projection of applied WAL records

The Msg reader takes ownership of the decoded Raft entry payload. For
canonical V1 events and delivery receipts the standalone library validates
the shared timeline types and derives the partition. Other spellings and
domain records go through the compatibility decoder. Logic still decodes
and validates each record before applying the transaction. Local projection
continues to use typed images. No WAL, route context or msgtrans frame
format changed.

The remote request builder consumes the validated payload instead of
serializing the whole image back to JSON. A test checks allocation identity,
byte equality including whitespace, malformed inputs and the no-op marker.
This saves one JSON serialization on the Msg side. Raft entry decoding,
request framing, network I/O and Logic decoding still have a cost.

The Msg library passed 88 cases and the executable passed 109. The new
reader fixtures verified partition and epoch selection for V1 and a domain
refusal, then read a native WAL with an account boundary between two
messages. Both batches preserved the original payloads. The dev executable
linked successfully. Three ignored PostgreSQL recovery cases were explicitly
run and passed. The two-Logic directory integration passed with its typed
projection source. A complete release run with the new remote reader is
still required to measure end-to-end impact.

### Single-region coordinator startup

The standalone Msg runtime opens the complete native journal set before
listeners start. It checks coordinator leadership, durable current-term
application and shard ownership before constructing the projection workers.
The coordinator term fences all projection slots even if a data group
elects a different leader. A serving coordinator retires on lost leadership,
term change or unresolved forwarding. The application still supplies the
process restart, ChatServer and Logic connection setup.

Local and remote startup now share one full ReadIndex barrier and route
publication path. Recovery receives the live projected positions only after
the barrier. For multiple groups the reader validates 4,096 rows, acquires
every startup slot and checks for pre-existing routes before publishing
any of them. The standalone fixture holds the last slot or disconnects a
projector during recovery and checks that every slot stays empty. Startup
fails closed on a busy slot. Normal partition moves retain their own locks.

The standalone library passed 89 cases. The executable passed 110,
including two groups with different leaders and a delayed shard binding.
Three PostgreSQL recovery tests ran separately and passed. The dev build
and two-Logic directory integration also passed. These checks do not
replace a release cluster restart with active Gate sessions.

### Gate-facing voter ingress

Both the opaque TCP relay and the routed msgtrans listener now build in
the standalone Msg library. The executable provides TLS file paths and
the authenticated peer keys. The direct coordinator's application handlers
remain in the compatibility server. The routed ingress still authenticates
each registration and pins each link to one coordinator term.

The 4,096 partition semaphores share one allocation. Forwarding borrows
a permit from the link's shared array instead of incrementing a separate
reference count on every channel request. A saturated link can now send
up to 32 busy replies concurrently without awaiting a reply in the lease
polling loop. At that limit it stops taking additional queued data until
a slot opens. The independent heartbeat lane and existing data byte
budget remain in force. The production request limit remains 2,048.

The TLS fixture reduces the per-link limit to one, holds that request
without an upstream receipt and sends 64 excess writes plus a renewal.
It checks busy replies against the original binding, confirms that the
writer saw only the original request, then submits successfully over the
same link after timeout. Six existing ingress tests moved into the library.

### Peer journal timing diagnostics

The two-Logic directory fixture hit its 500 ms full peer journal deadline
on two suite attempts. Both are failures. Two standalone reruns before
instrumentation and three with PRIVCHAT_SUBMIT_TIMING=1 passed on fresh
databases. An attempted separate binary-directory fixture lacked the
role-specific database URLs and was excluded from the samples.

Match logic_peer_timing and msg_peer_timing by traceId and request order.
The former reports preparation through transaction completion and the
response send wait, the latter measures the caller's RPC through receipt
before decoding. These overlap. Neither emits event contents. The six
4,222,182-byte replies in the three timed reruns took 12.6–47.8 ms each
at the caller. No timed sample reproduced the failure. The original
intermittent timeout is still open and no deadline was increased.

The third suite attempt passed 96 standalone tests, 104 executable tests,
three explicit PostgreSQL recovery cases and the two-Logic directory case.
The dev Msg executable linked. Release cluster validation remains separate.

### Gate link teardown under concurrent delivery

Msg keeps virtual sessions in the owning link's map. Unregistering a
link detaches that map before cancelling deliveries or draining callbacks.
Cleanup visits only that link's map capacity, with no global session scan
or temporary ID vectors. Ordinary frames take a shared registration guard
and no longer clone the Gate name. Preflight and return delivery check the
same registration, lease and session mapping.

All seven server link tests passed, including removal of an older link
with the same public session number and preservation of the replacement
delivery token. The server dependency check passed. This checks isolation,
not a throughput or tail latency improvement. The running soak uses an
earlier revision.

### Standalone regional authority

The Msg library now implements Authority, including submission, read
barriers, journal reads, generation reuse, projection waits and partition
handoff. The binary provides the business image classifier and read timing
hook. Application assembly and the embedded projector still link the root
package. The handoff test moves ownership after apply and verifies that a
new owner at 999 cannot release a write awaiting 42 on the original group.

After correcting fixture access to the WAL window, the final pass ran 97
standalone tests, 105 binary tests (including the same authority fixture),
three explicit PostgreSQL recovery cases and the two-Logic directory test.
The dev binary linked. The first directory run timed out on the full peer
journal. An isolated timed rerun measured 26.9 and 19.9 ms for 4,222,182
byte responses. The intermittent failure remains open. No timeout changed.
Release and soak results for prior revisions do not cover this change.

### Isolate call signaling from channel authorization

Following privchat-docs d4deae6, Msg lazily caches a separate msgtrans
connection per Logic seed for CallPeer. Foreground admission, shared RPC
limits, lease fencing, the 500 ms deadline and the no-replay rule remain
unchanged. PRIVCHAT_LOOKUP_FAILURES or PRIVCHAT_SUBMIT_TIMING reports
queue, acquisition or exchange failures with traceId and no payload.

All 52 internal directory-link tests passed. The two-Logic PostgreSQL
fixture concurrently checked channel snapshots during full journal reads.
The two 4,222,182 byte responses took 110.480 and 84.993 ms at the caller.
These samples do not establish the cause of earlier intermittent timeouts
or a change in production latency.

### Supervise remote and embedded projection through startup

The standalone Msg library now owns remote writer marking, worker startup,
route recovery and supervision. Before startup, both modes check the serving
term and bind each group to the exact progress channel observed by reads.
Equal cursor values cannot substitute for the correct channel. Supervision
checks worker exit before polling recovery and again before polling ingress.
The application still owns the writer session and embedded SQL adapter.

The standalone library passed 100 tests, the binary passed 105 and three
explicit PostgreSQL recovery tests passed. This includes refusal of swapped
and shared cursor channels, failed recovery and a worker exiting during
recovery. The normal standalone dependency graph excludes SQL drivers.

Local two-group crash exercises paired the new dev Msg with frozen f9d873e
server companions and the corresponding SDK. Both killed the leader after
quorum apply with projection pending and lost the ACK. Both recovered the
same ID with a single commit. Embedded read reconciliation took 14.540 s,
remote 15.471 s. Three voters agreed through [31, 15] and [47, 24]
respectively. The remote case also replaced Logic, renewed leases and
verified two File owners. These mixed builds test recovery semantics only.

### Standalone voter event loop and coordinator task ownership

The Msg library now drives the voter lifecycle, TLS peer transport,
directory eligibility, proposal batches, pressure sampling and voter metrics.
The application supplies a one-use leadership callback, business inspection,
application metrics and process retirement. A JoinSet owns the coordinator
task so early voter exit requests cancellation. The voter observes task
completion during network waits and between batches under sustained load.

The standalone library passed 104 tests. A child process started three
voters with separate loopback msgtrans TLS listeners and native WALs,
elected a coordinator and committed and applied a proposal. This test also
passed three additional runs. The Msg binary passed 105 tests and three
explicit PostgreSQL recovery cases. The dependency check passed.

Two local two-group exercises used the dev Msg with frozen f9d873e
companions. Both killed the leader while projection was pending, recovered
the same ID after ACK loss and verified one commit. Embedded read
reconciliation took 18.628 s. Remote projection with PostgreSQL promotion,
Logic replacement, routed ingress and pooled Gate connections took 16.150 s.
Final three-voter prefixes matched at [31, 15] and [54, 17]. These exercises
do not measure release throughput or replace the 24-hour soak.

### Batched WAL reads for replication, apply and restart

The voter now reads adjacent records in pages of at most 32 entries and
2 MiB. Each record retains its checksum, index and term checks. Replication
can include unapplied and membership entries. Speculative timeline reads
still reject both. The range test counted three positional reads for 65
adjacent small records. This is an I/O count, not an end-to-end speedup.
Mixed apply tests changed six entries across the old and new suffixes in
separate attempts. Each failed before publishing progress and the original
batch survived reopen.

Msg now recognizes canonical read cursors, send refusals and rejected
commands without the application decoder. These records require projection
and do not consume PTS. Logic and Msg share refusal validation.

The standalone Msg suite passed 107 tests, the executable passed 108 and
three explicit PostgreSQL cases passed. With dev Msg and frozen f9d873e
companions, archive replay and cold restart matched voter prefixes at
[118, 802]. The routed pooled Gate run with Logic replacement and PostgreSQL
promotion recovered the original ID with one commit after ACK loss and
leader SIGKILL. Read reconciliation took 11.291 s and final prefixes matched
at [54, 17]. Release capacity and 24-hour validation remain separate.

### Msg registration and startup

The Msg library resolves standalone Logic clients and regional projection
settings before launching the application. Registration and voter startup
use one validated Raft configuration. Changing the file after resolution
cannot switch the running voter to a different identity or ingress.
Only routed discovery publishes follower eligibility. Startup errors after
agent creation now await directory shutdown.

The library passed 109 tests without default features. The executable
passed 108 tests and three additional PostgreSQL recovery cases. The wire
benchmark, partition subprocess and full-volume fixture require separate
runners. The executable still uses the root package for ChatServer.

Local integration used dev Msg with frozen f9d873e companions. Multi-Gate
standalone passed with two File publications and owner restart during
upload. The pooled routed test replaced Logic, promoted PostgreSQL and
killed leader 1 after ACK loss. Leader 3 recovered the same ID with one
commit. Reads reconciled in 22.109 s and all three voters agreed through
[54, 17]. This functional run does not establish release latency or soak
stability.

### Reading the local crash timer

The original 60 s limit includes the pre-kill checks, PostgreSQL promotion,
File work, the SDK process restart, retries and SQL assertions. Each
`crash_span` reports monotonic milliseconds since the preceding observation
and cumulative milliseconds since the original start. Polling and audit
work count toward the spans. Elections and projection may overlap them.

Two local runs with 3507a9e release binaries, two groups, pooled routed
Gates, remote Logic projection and PostgreSQL promotion measured 22.779 s
and 22.805 s overall. The interval from releasing the SDK child to observing
its cross-Gate marker took 15.692 s and 15.675 s. That interval includes
authentication, bootstrap, pending message recovery, duplicate submission,
GetDifference and history RPCs. In the second run the harness observed the
successor listener by 4.810 s, routed ingress by 5.129 s and released the
SDK at 6.025 s. These are fixture observations. Isolating the long interval
requires timing the client steps and their corresponding server calls.

### Pending SDK messages after a lost ACK

The recovery child emits monotonic stage markers. The harness reports
only fixed names and numeric times from the ordered prefix. The outbox
span starts after explicit bootstrap and ends when the local message has
a server ID, is sent and has left the queue. It includes polling. A message
may already have converged during synchronization.

Four local release trials alternated SDK 162e366 with timing enabled and
ae6b22a against 3507a9e servers. Each killed the leader after losing an ACK,
promoted PostgreSQL and checked pooled Gate recovery with remote Logic.

| SDK | Outbox wait (ms) | Retry and history (s) | Whole check (s) |
| --- | ---: | ---: | ---: |
| Baseline | 0.657 | 2.513 | 14.191 |
| Recovery wake | 0.238 | 2.351 | 14.547 |
| Baseline | 14714.024 | 15.305 | 21.254 |
| Recovery wake | 10.613 | 3.416 | 16.713 |

The slow baseline spent 14.714 s waiting for local confirmation and
7.178 ms in the explicit duplicate submit. After successful sync the SDK
now schedules one check of due work per session and inbound epoch. The
15 s health check remains a fallback. All four trials preserved one commit
and equal voter prefixes [54, 17]. The two patched reader checks took 5.495
and 5.809 s. Concurrent capacity tests shared the host. These samples
cannot establish a tail percentile or a server throughput change.

### ReadIndex admission under concurrent writes

Msg collects read waiters directly per group and reuses their vector when
issuing ReadIndex. The read-only path has no projection cursor argument
and skips write admission, path construction and index pressure sampling.
Writes still sample pressure on admission and the periodic voter tick
still updates the gauges. A cohort checks outstanding local and forwarded
writes once, after collecting waiters and before requesting quorum.
The result is never cached across rounds. Cancellation of a pending write
still fences the next read round.

The library test submitted 32 readers, cancelled one and counted 32 checks
for 32 live pending writes. The previous loop walked all 32 writers for
each of the 32 calls, including the cancelled reader. This counts status
checks only. A three-voter test shared a single quorum round between two
live readers while a write awaited its batching deadline. Both receivers
remained empty before replication and returned the pre-write index after
quorum. The queued write subsequently committed and survived WAL reopen.

The Msg library passed 110 tests and the executable passed 108. Three
PostgreSQL recovery tests passed separately. With dev Msg and f9d873e
companions, the four-group remote Logic run verified 400 durable messages,
300 first receipts and equal prefixes [152, 238, 224, 226]. The two-group
routed run verified a single commit after ACK loss, leader termination and
PostgreSQL promotion. All voters matched at [54, 17]. These local checks
do not measure a release throughput improvement.

### Typed receipt and read cursor admission

The internal authority accepts a validated receipt or read cursor with
its channel and serialized record bound together. The root adapter no
longer clones receipts into Logic's domain enum. Multi-group Msg computes
the partition from the validated channel without parsing the JSON again.
Single-group Msg still uses its original foreground path. Multi-group
receipts alone use the delivery lane. Cursors retain the global generation
fence. A route handoff after apply still waits for the original group's
projection index. The encoding, stored log and inter-service wire are
unchanged. Other domain records still use the application classifier.

Tests compared both records byte for byte with the existing Logic images,
including a receipt with the maximum unsigned session ID. Invalid cursors
and self-receipts failed before admission. The Msg library passed 111
tests, the executable passed 110, and three PostgreSQL cases passed
separately. Local integration paired dev Msg with 3507a9e companions and
SDK 162e366. Four groups persisted 400 messages with 349 first receipts
observed. Voters agreed through [201, 238, 224, 226]. In the two-group
routed test, promotion and leader loss preserved the message ID, one
commit and equal prefixes [54, 17]. The whole check took 23.166 s with
the older SDK. Release capacity and soak results remain separate.

### Channel records shared by Msg and Logic

The internal crate owns the frozen field layouts and deterministic checks
for CreateGroup, CreateDirect, RepairDirect and Preference. Logic still
selects authorized participants, allocates versions, runs rollback previews
and applies the SQL transactions. Its transparent plan wrapper keeps the
existing planning and persistence methods.

For these canonical records Msg uses the shared checks in multi-group
placement, WAL inspection and remote projection. They have no message
position and require projection before speculative reads can advance.
The multi-group byte path also recognizes ordinary V1 and Delivered records
without the root decoder. Noncanonical encodings and other domain variants
still use the application adapter. The single-group enqueue path is unchanged.

The four archived records round-tripped byte for byte through Logic.
Msg rejected invalid versions and preference operations without invoking
the domain fallback. Tests passed for the Msg library (112), executable
(111), Logic library (40), three PostgreSQL recovery cases and the isolated
directory moderation case. The local multi-Gate run used dev Msg and Logic
with 3507a9e Gate and File and SDK 162e366. Standalone Direct creation,
retry, preference writes and two File publications passed. The two-group
routed run replaced Logic, promoted PostgreSQL and switched from leader 1
to 2. Preferences recovered and Direct repair replicated. ACK loss resulted
in one commit and identical voter prefixes [54, 17]. The full recovery
check took 23.077 s. These are functional results with the older SDK.

### Single-region group replay and projection boundaries

Msg validates canonical Membership, GroupJoinNotice and GroupProfile WAL
records using the shared group-records feature. Membership alone has no
timeline position. Join and rename notices preserve their event position
and require projection. Logic checks the actual audience inside the write
transaction. Legacy records with omitted versions remain readable.

Local checks passed for Msg library (113), Msg binary (112), Logic (40),
three PostgreSQL recovery tests and the remote moderation directory test.
The two-group archive run recovered four groups and eight membership
projections with voter prefixes [116, 792]. Routed ingress passed Logic
replacement, PostgreSQL promotion and leader 1 to 2 with projection pending.
A lost ACK produced one commit with the original ID. Recovery took 22.293 s
including 15.592 s for SDK retry and history. Admin join verified the notice,
PTS and recipients after joining. All voters reached [54, 17].

Both runs used freshly compiled dev Msg and Logic with release Gate/File
3507a9e and SDK 162e366. The runtime fixture had a stale source copy from
parallel setup. It used the same scripts and prebuilt binaries copied from
the verified build tree. These checks establish local functional behavior
only. Release latency and 24-hour stability remain separate gates.

### Identity routing and bounded projection reads

Msg validates Account and Refresh records through shared types. Account
operations share partition zero and terminate a projection batch. Refresh
uses its owner and legacy Mute uses the channel. These operations require
projection and do not advance message PTS. Logic owns the SQL transactions.

The live projector now pins up to 32 applied entries within 2 MiB under
one index read lock. Disk reads, integrity checks and decoding happen after
unlocking. Contiguous frames can share one read. The single-entry path
skips page allocation. A callback stops decoding at an account or move
boundary. Recovery from archives retains its separate reader.

Local dev Msg and Logic with release Gate/File 3507a9e and SDK 162e366
passed two-group archive restore (prefixes [120, 800]) and routed remote
projection with PostgreSQL promotion and leader loss (prefixes [54, 17]).
The lost ACK produced one commit and the original ID in 15.071 seconds.
Msg library 116, Msg binary 113 and Logic library 40 tests passed, plus
three PostgreSQL recovery tests and one directory moderation test.
The contiguous synthetic page used one physical read for 32 entries.
The identity-only intermediate build also passed standalone discovery,
two File publications and SIGKILL upload resumption.

**Open release gate.** Separate preflight phase3-20270101143742 on
39ade14 with SDK ae6b22a failed one of six remote burst rounds. In round
two with four groups, all three unaffected workers exceeded 12 seconds
(13.595–13.869 s of sequential RPCs each). P99 was 930.146 ms and 400
durable messages were verified. One projection failure is expected from
the trigger. The host was shared with builds and tests. Neither the cause
of the delay nor an end-to-end improvement from this change is established.

### Complete Msg WAL decoding without a root-package fallback

Msg decodes the 19 current operations directly, including session changes,
push registrations, login audits, friendships, blocks and assistant bindings.
Placement, applied effects and remote projection share the same typed decoder.
Whitespace and escaped JSON tags follow the same validation path. Unknown
variants fail closed. The original allocation is forwarded to Logic. SQL
row mapping, preconditions and business writes remain in Logic. The binary
still uses the root coordinator and embedded projection adapter.

Local tests passed for the Msg library (118), binary (113), Logic (41),
three PostgreSQL recovery cases and directory moderation. The root library
passed 627 default tests and 24 opt-in cases with isolated PostgreSQL and
Redis. The comment-only presence test was excluded. Multi-Gate standalone
and two-group routed failure injection used dev Msg and Logic with release
Gate/File 3507a9e and SDK 162e366. Logic replacement, PostgreSQL promotion,
leader loss and a lost ACK recovered one commit in 15.524 s, with matching
prefixes [54, 17]. This does not measure release throughput.

### Last activity under concurrent heartbeat, flush and timeout

Logic owns the PostgreSQL last-seen repository. The root package re-exports
it for embedded callers. Batch reads and writes use arrays. Writes keep
the newest timestamp, including duplicate IDs across chunk boundaries.
A successful flush only removes pending observations matching that snapshot.
Timeout selection rechecks the observed timestamp. Reading historical data
does not add an offline user to live heartbeat tracking. ConnectionManager
continues to determine online status. This change moves SQL ownership and
does not yet implement a remote-only presence store.

Root tests passed 628 default plus 25 opt-in with private PostgreSQL and
Redis. The formerly empty last-seen test now exercises real writes and
cleanup. Dev monolith, Msg and Logic with release Gate/File 39ade14 and
SDK ae6b22a passed monolith TCP, standalone directory with two File owners,
and two-group routed failover with PostgreSQL promotion. One commit survived
ACK loss in 15.309 s, with matching voter prefixes [54, 17].

### Batched presence visibility

The RPC caps requests at 100 IDs. Logic looks up direct channels for the
requested peers in both orientations in one query. PresenceService still
handles self, zero IDs and denied targets. If the lookup fails, no peer
is granted visibility. The live connection manager remains authoritative
for online status. The standalone root test suite passed 628 default and
26 opt-in cases, including the real PostgreSQL visibility fixture.

A local psql comparison used prepared statements over a Unix socket.
The temporary table had 100,000 unrelated direct pairs (i+1000, i+2000)
for i=1..100000, and viewer 1 paired with 2..81, alternating orientation.
Channel IDs matched peer IDs in the second set. A partial btree on both
direct user columns with channel_type=0 was analyzed before the run.
For targets 2..101, one warmup and 11 measured rounds each returned the
same 80 matches. Median summed psql timing for 100 sequential lookups from
84ba9ac was 2.874 ms versus 0.105 ms for one array query. The fixture
measures local query cost only, excluding RPCs, live sessions and fanout.

The local fixture used dev monolith, Msg and Logic with release Gate/File
39ade14 and SDK ae6b22a. Monolith TCP, standalone directory and two File
publications passed. During pending projection, PostgreSQL promotion and
leader replacement (1 to 3) recovered one commit with the same message ID
in 12.450 s. Final voter prefixes matched at [54, 17]. These functional
checks do not replace the release burst or 24-hour gates.

### Phase 3 presence over the existing Logic connection

Following the contract in docs/GATE_MSG.md (a9faeba), both the standalone
channel writer and the regional planner serve presence queries and
transactional last-seen updates. Msg retains connection state and retries
pending observations in memory. A completed batch only removes matching
timestamps. Graceful directory shutdown attempts a two-second flush before
lease withdrawal. Process death or lease loss can still discard pending
observations. They are not durable chat events.

Local verification used dev builds of the monolith, Msg and Logic, with
release Gate/File (39ade14) and SDK (ae6b22a). Internal passed 56 tests,
Logic passed 42 (8 opt-in omitted), root passed 628 plus 26 opt-in with
isolated PostgreSQL and Redis. The separate directory integration test
confirmed max timestamp across duplicate and reordered writes, then rejected
updates and cleanup from a superseded writer and checked the row. All 36
directory fixture checks passed. Monolith TCP and multi-Gate standalone
directory runs passed, including the PostgreSQL log assertion that only
logic-channels wrote last-seen data, plus two File owners and resume after
SIGKILL. These checks do not establish full Msg database isolation,
release throughput or 24-hour endurance.

The same binaries passed the two-group routed Raft crash scenario with
pooled connections and remote projection. PostgreSQL promotion retained
leases, grants and the receipt before replay. Leadership changed from
voter 1 to 3. After SIGKILL and a lost ACK, the SDK recovered the same ID,
one commit and reconciled reads. Only logic-planner wrote presence rows.
All voters agreed through [52, 17] and finally [54, 17].

### Split initialization and the Msg serving barrier (6686b5c, 7b0de30)

The split test directory contained just four server executables and an
examples link for the test harness. Msg generated the initial configuration
without loading the supplied invalid database URL or missing Raft file.
A second generation refreshed the configuration while preserving the key.
Msg refused migration. Logic performed the migrations. This verifies the
executable layout, not removal of the embedded ChatServer dependency.

The kernel now owns the production WAL inspector and consumes the elected
term to supervise route recovery, projection and delayed ingress. The
isolated TLS election fixture deliberately swaps a cursor after committing a
command. The mismatched cursor is rejected before either factory can open.

An intermediate dev build timed out waiting for login notification recovery.
Five claimed notices had no message or dedup row. Two successive leaders
logged fatal Tokio worker stack overflows in one run. The fix pins the
deferred listeners and login notice futures on the heap. No stack size,
claim lease or test deadline was increased. The crash fixture now checks
voter logs during the wait and fails on an abort even after another election.

Using the same four dev binaries with SDK ae6b22a and the earlier release
test helpers, the two-group pooled routed run with remote Logic projection,
PostgreSQL promotion and a killed leader passed twice on fresh databases.
Both runs advanced from voter 1 to 2, completed login notices, reconciled a
lost ACK with one commit and ended with identical prefixes [54, 17].
The corresponding local-projection crash run passed with [31, 15].
These are recovery checks on one host, not latency targets or a soak result.

The final build passed 118 kernel tests, 113 Msg binary tests, one split CLI
test, 628 root library tests and 54 capacity harness tests. The kernel wire
benchmark, five binary fixtures and 26 opt-in root tests were excluded from
these counts.

The same binaries also passed multi-Gate standalone discovery with independent
Logic and two File owners. The original upload resumed after SIGKILL. The
SDK exercised published objects and HTTP ranges, and the acceptance checks
observed 13 committed heads and matching message counts.

### Reopening projected Direct channels (contract 1d173c1)

A complete pair now uses one Logic query under a shared read barrier. The
exclusive planner still handles missing or partial pairs and rechecks after
the lock transition. The extra lookup on a miss is a cost for first opens.
Deploy Logic before Msg. A refused operation 78 stops the read.

Run `python3 scripts/bench_direct_reopen.py` against a disposable local
PostgreSQL socket with PGHOST, PGUSER and PGDATABASE set. In one run over
100,000 reversed pairs and 200,000 user views, prepared statements for 101
distinct pairs returned identical rows. Median summed psql timings were
8.402 ms for the previous plan and row read, 0.179 ms after making the
partial-index predicate explicit, and 0.061 ms for the single query.
EXPLAIN showed a sequential scan for the old plan and index scans for the
other two. These are local SQL timings under shared host load. They exclude
Raft, service hops, transaction control and SDK work.

The directory integration fixture rejected missing views and reopened a
repaired pair twice concurrently without advancing the version sequence.
In the two-group routed crash run with PostgreSQL promotion, the replacement
coordinator replicated exactly one repair per voter. Four concurrent retries
through the admin API preserved the receipt, message count and PTS. The
Logic planner log showed four ready reads and no allocating plan during
the retries. Final voter prefixes matched at [54, 17] remotely and [31, 15]
with embedded projection. Both runs used four dev service binaries and
release test helpers, without a monolith executable.

### Msg owns the Gate link lifecycle

The Msg library now builds the internal TLS listener and manages registration,
leases, virtual session routes, route refresh and disconnect cleanup. With
default features disabled its normal and build dependency graph passed
the kernel check. The reverse routing test kept a snapshot across unlink,
observed cancellation and rejected a late receipt after session reuse.
The binary still uses the root ChatServer for application dispatch.

Local dev tests passed for the standalone Msg library (123), split CLI (1),
Msg binary (113) and root library (623). The 32 ignored cases include the
release wire benchmark and dedicated storage, recovery and service fixtures.
The build, dependency, directory and capacity script suites passed 99 tests.

With only the four service binaries installed and release SDK helpers,
both two-group crash runs recovered the original message ID after a lost
ACK and SIGKILL, with one commit. Direct ingress reconciled the read in
12.099 s and all three voters agreed at [31, 15]. Pooled routed ingress
with Logic replacement and PostgreSQL promotion reconciled in 16.008 s
and agreed at [54, 17]. Four concurrent Direct reopens retained the receipt
and PTS. These local fault timings include SDK checks and do not measure
steady-state throughput or certify a 24-hour run.

The two-Gate single-Msg directory run verified both File publications,
signed byte ranges, original upload session recovery after SIGKILL and
13 committed heads/counts. It also admitted an authorized send during
a stalled stats request. The monolith then passed the same TCP client
phases (1–5, 8 and 11–14).

### Device fanout and reverse delivery

Msg now binds the Gate delivery handle to its own listener and route table.
The monolith binds a local transport. The application no longer constructs
Gate control frames or holds the transport handle read lock during a send
or a disconnect. The internal adapter still copies the body into each
contiguous Gate frame. No wire or protocol changes are required.

The previous dispatcher cloned a closure containing an encoded Vec for
each device and cloned that Vec again inside the closure. The new path
shares Bytes across devices and moves it directly for a single target.
It builds no per-message local owner map. Detailed device diagnostics
only take a second index snapshot when the trace target is enabled.

Run `bash scripts/bench_device_payload.sh` with the locked bytes crate
cached. Three local release runs on a shared host produced these ranges
of nine-sample medians, in ns per fanout to three devices.

| Payload | Previous copy pattern | Shared bytes |
| --- | ---: | ---: |
| 256 B | 227.6–524.1 | 83.1–128.2 |
| 4 KiB | 690.3–1050.1 | 188.5–191.2 |
| 64 KiB | 21348.1–38926.8 | 1135.9–1188.9 |

The microbenchmark models allocation and cloning with the same fresh
input copy on both sides. It excludes scheduling, encoding, network I/O,
Raft and projection. Use the release load tests for throughput and p99.

On the development build, the concurrent fanout test checked that three
device futures use the original 64 KiB allocation. A peer timeout did not
discard another device's ACK. Direct QUIC migration, rejection of changed
proxy addresses, duplicate slots and late receipts passed. Tests passed
for the Msg kernel (124), split CLI (1), Msg binary (113) and application
(624), with 32 opt-in tests ignored. The four script suites passed 99 tests.
In local two-group SIGKILL tests with release SDK helpers, the original
ID survived lost ACKs with a single commit. Direct and routed read
reconciliation took 10.370 s and 15.262 s respectively, with matching
three-voter applied prefixes [31, 15] and [54, 17]. The routed run included
Logic replacement and PostgreSQL promotion.

Separately, the earlier release candidate abe10f6 with SDK ae6b22a
failed 1/6 remote burst trials (phase3-20270101163421). Round 2 with four
groups recorded sender p99 1497.227 ms against the 1000 ms limit. None
of the three unaffected workers completed in 12 s. All 400 IDs, PTS and
dispatch rows persisted. The host reported one-minute load 24.13. SDK
head actor queue wait reached 872 ms on worker 1, group 1 ReadIndex
process maximum was 1004 ms and group 2 delivery proposal maximum was
1131 ms. These values cover different scopes and cannot be added or
used to attribute the failure to a single component. This candidate did
not qualify for long testing. The new dispatcher still needs release
burst and soak results.

The development monolith and four-service directory run both passed
TCP client phases 1–5, 8 and 11–14. The latter verified 13 committed
heads/counts, two File publications, signed ranges and resumption of the
original upload session following SIGKILL.

### Published WAL terms on each voter

The RawNode writer keeps the applied and last (index, term) pairs from
the published native WAL index. The pair at the same tail index is
replaced on suffix conflict. Opening the WAL, replacing a checkpoint
and installing a snapshot derive both pairs from the new index. No
additional journal record or protocol field is involved. Arbitrary
intermediate terms still use the shared index. Quorum and projection
checks are unchanged.

The kernel test held the shared view's write lock while another thread
queried last_index, term(applied) and term(last). All queries completed
before lock release, including after truncation, same-length replacement,
failed overwrite, apply-only advancement, recovery and snapshot install.
The test also verified the intermediate term and both range errors.
This establishes lock independence for those calls. End-to-end latency
requires separate measurement.

The development kernel passed 125 tests, the split CLI passed one and
the Msg binary passed 113. Six opt-in fixtures were excluded. Passing
tests include process exit during checkpoint publication and snapshot
installation, a committed prefix ahead of apply, and quorum replies
during a neighboring group's blocked journal.

Both local two-group crash fixtures with dev service binaries and release
SDK helpers recovered the original ID exactly once. Direct ingress
reconciled in 10.290 s, with all voters at [31, 15]. Pooled routed ingress
with remote Logic replacement and PostgreSQL promotion reconciled in
15.673 s, with all voters at [54, 17].

### Typed embedded projection source

Logic supplies a typed source, startup transaction, store and record
through privchat-internal. The Msg library owns the launch sequence,
WAL reader, context validation and worker supervision. The application
now supplies only a source to Service::local. The decoder keeps the
typed Logic record through apply. Account boundaries, no-op handling
and the single-group partition rule retain their previous behavior.
The remote path continues to pass original WAL bytes over msgtrans.

The binary's region/projection and region/routes modules now compile
only for tests. The binary still uses the root application to configure
and run ChatServer. Rust callers of Service::local now supply a reference
to an EmbeddedProjection, and ChatServer::projection_source returns
an opaque implementation of that interface. No changes are required
to operator configuration, on-disk records or the wire protocol.

The isolated kernel passed 126 tests, the split CLI passed one, and
the Msg binary passed 113. The account boundary and routing checks
used the same WAL records with both decoders. Three additional PostgreSQL
tests passed in an isolated cluster: lost projection commit receipt,
old-term sequence fencing and rollback, and PostgreSQL ahead of all
three apply markers. The wire benchmark, partition subprocess and
full-volume fixture were excluded. The script suites passed 99 tests.

The four-service development build with release SDK helpers reconciled
the lost ACK and SIGKILL in 10.801 s with embedded projection and 15.357 s
with routed remote projection, Logic replacement and PostgreSQL promotion.
Both recovered the original ID with a single commit. All voters agreed at
[31, 15] and [54, 17] respectively. These are recovery checks on one host.

### Single-region application launch

The Msg library now selects standalone or voter startup from the validated
deployment. For a serving coordinator it installs the elected authority
before constructing a business application, binds the same authority to
the Gate listener, and selects the projection source. Only a recovered
coordinator opens the application entrance. Retirement still re-execs
without the bootstrap flag. The binary region module is test-only.
The production binary continues to use the root CLI, logging, ServerConfig
and its business application adapter.

With default features disabled, the Msg kernel passed 126 tests. The split
CLI passed one and the Msg binary passed 113 plus three isolated PostgreSQL
tests. The script suites passed 99 tests. The test-only voter launched
through the same source as production. Stopping a projector moved both
groups to term 2. The test checked the original commits and new writes,
then found the three voters aligned through [61, 28].

The replacement test dropped the first snapshot to learner 4 in both
groups, verified both sender timeouts and subsequent checkpoint installs,
then completed joint consensus with voters [2, 3, 4]. Two Gates registered
on the replacement leader. After a full restart, the voters agreed at
[73, 42]. The stale PostgreSQL fixture was rejected without a partial
cursor change.

Both two-group SIGKILL fixtures recovered the original message ID with
one commit. Direct ingress reconciled in 9.837 s with voters at [31, 15].
The pooled routed run replaced Logic and promoted PostgreSQL, reconciled
in 13.232 s and reached [54, 17]. These local recovery checks used dev
binaries and release SDK helpers.

The standalone Msg discovery run passed with two Gates, remote Logic and
two File owners. It checked signed HTTPS range downloads on three objects,
resumed the original upload session after killing its owner and reconciled
13 messages. A stalled stats request did not block an authorized send.

### Account creation and system sender checks

Embedded Logic now checks the stored sender type and performs both forms
of account insertion. The compatibility caller supplies the transaction,
retains account ordering and submits the prepared image for Raft. The
three possible duplicate checks use a single SQL statement. This reduces
round trips for new accounts with multiple keys. It does not measure
message throughput or eliminate the compatibility process's pool.

The isolated PostgreSQL account fixture rejected duplicate IDs and
case-insensitive names and emails in order, recorded exactly six changes,
rejected out-of-order replay and compared every restored user row after
duplicate replay. The kernel ran 126 tests, split CLI one, Msg binary 113
plus three PostgreSQL cases and regional account replay one. The script
suites passed 99 tests. The wire benchmark, volume-full test and subprocess
fixture were not run in this round.

The initial routed run failed the SQL audit because it expected the old
sender query. The revised audit matches the exact Logic role and query
with COALESCE and requires an extra rejected send from a NULL-type account
in the stall fixture. On rerun, Logic replacement and PostgreSQL promotion
passed. Routed lost-ACK recovery took 17.136 s with identical voter
prefixes [54, 17]. Direct recovery took 10.847 s at [31, 15]. Both
recovered the original ID with one commit. The standalone Msg directory
run reconciled 13 messages and two File publications. These local dev
runs are functional tests, not release latency measurements.

### Concurrent Direct replay after repair

Release 3d196a2 stopped at remote-pg with a combined receipt or timeline
failure. The old baseline could precede projection of the repair notice.
That race is possible, but the old diagnostic cannot establish which
condition failed. The original preflight remains failed.

The fixture now waits for the exact third message in the channel head,
message and commit log at the same PTS after the three-voter repair check.
Each concurrent reply must match the original receipt. Count, PTS and
head ID must remain unchanged. The four read-only plan checks still apply.
With only this fixture delta, the retained 3d196a2 release passed remote-pg
on rerun. Development build e25d02c passed pooled routed failover. Both
finished with identical voter prefixes [54, 17]. These reruns do not
replace a complete release preflight.

### Atomic standalone badges and bounded cache batches

The standalone Logic transaction consumes the dispatch INSERT's unique
RETURNING rows in user order. A late registry collision rolls back the
badge with the savepoint. The standalone revoke and regional projector
share the cursor-aware discount. The regional planning transaction skips
that discount. Neither the post-commit cache queue nor server sends write
a second PostgreSQL increment. The cache queue now drops work on saturation
without holding a successful submit open. Both count RPC variants query
the durable projection. The standalone read path locks the PTS row before
reading membership, cursor and badge in a fresh statement.

Local Rust checks passed 126 kernel, one split CLI, 113 binary and 625
application library tests. There were 32 ignored entries across the suites.
The isolated group test forced badge overflow, checked rollback of PTS,
outbox, message and log, retried overlapping registry claims, changed
membership and revoked the original. Partial, stale, beyond-head,
concurrent equal reads and a departed reader were checked. Cache index
fanout was exercised across 513 users. The script suites passed 99 tests.

The first split run failed on missing SELECT(updated_at) for EXCLUDED.
An isolated role reproduced the denial. With the additional column grant
the directory run passed, including temporarily revoking UPDATE(unread_count)
from Logic, verifying no committed claim, head or message change, then
checking one increment after retry. The monolith and dual File runs passed.
In two-group Raft, direct and routed failover each recovered one committed
ID, with matching final voter prefixes [31, 15] and [54, 17] respectively.

These are local development binaries with release SDK helpers. One four-group
split attempt after the permission fix lost a driver before its first marker.
The other three groups completed. The diagnostic classified the exit as
unknown and recorded no PostgreSQL errors. The failure remains unresolved.
Two groups then verified 200 messages, 1,600 receiver rows and 24 badges.
The next four-group runs each verified 400 messages, 3,200 receiver rows
and 48 badges. Split group P99 ranged from 386.200 to 447.189 ms and
monolith P99 from 279.374 to 337.688 ms. The runs used a shared machine
and do not establish the overhead of splitting.

Four groups then completed ten consecutive 100-message batches each
in both deployments. Each run checked 4,000 message positions, 32,000
receiver rows, 48 badges and drain. The split run also checked 4,000
client registry claims. Group P99 ranged from 418.101 to 457.816 ms
(split) and 338.006 to 396.979 ms (monolith). The local driver reported
69.10 and 131.21 verified messages/s respectively, including SDK work.
These runs did not exercise partial reads after dispatch retention,
the release burst gate or the 24-hour acceptance gate.

## Grouped dispatch and retained unread counts

Logic owns dispatch storage, still called in process with a PostgreSQL pool.
The lease limit counts recipients before grouping. One claim batch loads
each event body once and shares the decoded push across recipients. Retry
counts, lease fencing and completion remain per recipient.

A local PostgreSQL binary COPY comparison with ef61e31 used one synthetic
event with 4,096 characters of content and a 4,096-byte canonical field.
For 1, 12 and 100 claimed recipients the old result measured 8,367,
100,173 and 834,621 bytes respectively. Grouped results measured 8,415,
8,635 and 10,395 bytes. This measures result size including COPY framing.
It excludes application decoding, delivery and network latency.

After dispatch cleanup, partial reads and revocations use retained messages
and membership intervals. Audit historical group and room intervals before
upgrading. Missing history cannot be inferred from current membership.

The isolated development builds passed 627 root tests, 126 Msg library
tests, 113 Msg binary tests and the split CLI test (32 ignored overall).
The PostgreSQL tests covered 103 leases across a 100-recipient boundary,
independent retry fencing, shared push identity and read/revoke after cleanup.
Both direct and routed two-group lost-ACK kills recovered exactly one message
with matching voter prefixes [31, 15] and [54, 17]. Monolith and standalone
directory scenarios passed, including File owner restart in the latter.

The four-group monolith verified 4,000 messages, 32,000 receiver rows,
48 badges and drain at 128.23 verified messages/s (group P99 546.546 to
611.542 ms). The split ten-round gate failed. Two workers exited early,
then three returned SDK Server errors on retry. With numeric diagnostics,
three workers reported 10100 and one reported 3 before their first marker.
Neither Gate reported request failures or deadlines. Do not infer a
throughput win or production readiness from the byte counts above.

A shorter four-round rerun passed with 1,600 registry claims, 48 badges
and drain. This does not clear the intermittent ten-round failure.

## Standalone sender snapshot

A registered standalone Msg now requests the same sender-only Logic view
as the Raft submit path. The previous optional full lookup collapsed a
failed remote read into a missing channel (10100). The new path propagates
service unavailability and never populates the channel cache with one
member. The split group gate counts the sender SELECT on logic-channels.

On the first four-group ten-round development run, one worker received
code 4 before its fourth marker. PostgreSQL logged a lock timeout waiting
for ExclusiveLock on relation extension in the Logic message dispatch
CTE. The fixture also counted nine snapshot lookup timeouts. The counters
do not correlate those reads to the failed submit. A repeat verified
4,000 sender reads, 4,000 registry claims, 32,000 receiver rows, 48 badges
and drain at 73.67 verified messages/s (group P99 529.800–556.470 ms).
The successful sample does not resolve the lock timeout.

The split CLI test, 126 Msg library, 113 Msg binary and 627 root tests
passed with 32 ignored. Both two-group crash scenarios recovered a single
committed ID after lost ACK with equal voter prefixes [31, 15] and [54, 17].

## Standalone message lock waits

The standalone Logic command previously inherited the 200 ms writer
fence timeout throughout dispatch. After the initial guard, only
MessageCommit can use up to 1 s per lock. Logic restores the short
limit before the final grant and writer checks. A smaller PostgreSQL
session setting wins. The extra SET operations are transaction local.
This changes neither retry semantics nor the four-second RPC deadline.

The directory-link Logic suite passed 43 tests with nine ignored by
default. Two of those ran separately against a disposable PostgreSQL:
writer fencing and message lock phases. The latter checked session
limits 0, 125, 350 and 5,000 ms and cleanup on both commit and rollback.
The 99 Python tests and dependency checks passed.

With the rebuilt Logic and the previous development Gate, Msg and File,
two consecutive four-group runs each completed ten 100-message batches
per group, 4,000 sender reads and registry claims, 32,000 receiver rows,
48 badge checks and drain. Throughput was 76.26 then 93.94 verified
messages/s. Group P99 ranged from 624.212 to 669.960 ms then 423.279
to 457.056 ms. These shared-host results do not prove the storage stall
is gone, establish production throughput or satisfy the 24-hour gate.

Separately, release preflight a1e9f1c stopped during routed failover.
After PostgreSQL promotion the new coordinator had group 0 applied to
39 and persisted to 37 when its listener timed out. Its probe connection
failed. An isolated replay on the same release binaries finished with
one committed message and identical prefixes [54, 17]. The original
preflight remains failed.

The standalone fixture also required the message_writer role and the
one-second default at dispatch insertion for the delegated send. Outbox
and unread permission failures rolled back. The subsequent retry
preserved the receipt and one badge increment.

## Group posting checks in Logic

The sender-scoped sync/submit read now returns all_muted and
allow_member_post from the same statement as sender membership.
This removes the subsequent Msg policy query for ordinary members on
that path. Full-channel callers still use embedded Logic storage.
Upgrade Msg and Logic together. The sender envelope requires the extra
policy tag and rejects incomplete, mismatched or mis-scoped replies.

Local validation passed 126 Msg library, 113 Msg binary, one split CLI,
628 root and 44 Logic library tests (41 ignored by default). The separate
remote moderation integration test passed against PostgreSQL, including
a group policy change between reads. Direct and routed two-group crashes
recovered one receipt and the same voter prefixes [31, 15] and [54, 17].
Standalone discovery and dual File passed. A monolith fixture initially
copied an incomplete executable and macOS killed migration. The original
Cargo binary verified. After a verified atomic copy the monolith passed.

The first split four-group run overlapped builds and failover. One SDK
driver reported a device registration deadline before the first marker,
another reported service unavailable before round five. The fixture
counted ten Logic snapshot lookup timeouts. It recorded one-minute
host loads above 100. These are observations, not proof of causation.

After the development build finished, the same ten-round fixture verified
4,000 sender queries including both policy fields, 4,000 registry claims,
32,000 receiver rows, 48 badges and drain. Per-group P99 was 466.382 to
524.338 ms at 81.45 verified messages/s overall. Other jobs were still
running. This is not an isolated throughput comparison or a release pass.

## Online channel subscriptions

The previous admission path rebuilt a temporary set and scanned the
channel vector for every join while holding the two-index write lock.
Maintaining a set per channel makes duplicate admission, removal and
counting expected constant time. A delivery snapshot still copies the
recipient IDs. No order is promised across distinct recipient sessions.
Room delivery checks use point membership without cloning every
subscription of each candidate. Index mutations remain serialized.

On the same shared Mac, rustc 1.99.0, unoptimized standalone test builds
of src/infra/subscribe_manager.rs, identical prebuilt dependencies,
the existing 20,000-subscription limit test took 0.06 s, 106.13 s,
0.16 s in new / old (924919c) / new order. The old workspace test took
98.50 s separately. All eight module tests passed including concurrent
overlapping admissions and disconnects. These variable wall times
measure local index population only. They do not measure network fanout,
sync/submit throughput, or production capacity.

## Logic group settings and policy reads

Operations 79 and 80 cover group policy, active member settings,
friendship visibility and standalone settings changes. The standalone
writer checks the owner or mute administrator under lock. The regional
path retains the ordered change. An unavailable lookup no longer grants
permission by default.

The isolated development build passed 126 Msg library tests, one
internal framing test, one CLI test, 113 Msg binary tests, 628 server
library tests and 45 Logic tests. The separately enabled standalone
writer test rejected missing writer authority and Raft metadata. The
directory fixture exercises embedded and leased remote settings writes,
including member denial, a capacity below membership, preservation of
omitted fields, and malformed input. Its first malformed-input assertion
expected a transport error. The actual wire refusal is a single zero
byte. After correcting the assertion one run failed in the separate call
peer test with unexpected EOF. A fresh database replay with lookup
diagnostics enabled passed. This remains a failed sample.

Both two-group lost-acknowledgement runs passed. Applied prefixes
matched at [54, 17] with remote projection, routed ingress and PG
failover, and [31, 15] with local projection. The standalone directory
run verified two File publications and 13 committed heads. Both split
and monolith TCP scenarios passed phases 1–5, 8 and 11–14. These
runs predate the typed RPC registration change.

## Typed RPC registration

The per-module route strings and binding order match all 110 bindings
at 924919c. Of these, 90 Logic and 14 Msg methods have protocol
declarations. Six more Logic bindings remain compatibility-only. Six
declared methods have no binding. One notification is downlink-only.
The two generated routing tests and the two registry tests passed.
These check the four metadata vectors, direction and framing,
duplicate rejection, candidate filtering and replacement while an
old handler is blocked. They do not establish negotiated Gate to
Logic traffic.

The development build passed 631 server library tests (26 ignored),
126 Msg library tests (one ignored), 113 Msg binary tests (five
ignored), CLI separation and the internal point-read test. Both
two-group crash fixtures reconciled all voters at [54, 17] and
[31, 15] respectively.

An earlier release preflight on 2dba957 failed one of six capacity
bursts. In that sample the P99 of 400 submits including head reads
was 418.867 ms. None of the three unaffected senders completed within
12 seconds. Host load averaged 178.32 over one minute. This record
does not isolate a cause or count as a capacity pass.

### Registration build and call peer deadline

At cfd9e9c, the monolith and split TCP fixtures passed phases 1–5, 8
and 11–14. The split fixture checked two File publications, resumption
after killing the File process, and 13 committed heads. The Logic
library had 45 passing tests and nine ignored.

The full directory run failed on the 500 ms peer journal deadline.
The same test binary passed on a fresh database, then hit another
timeout. One subsequent attempt reused a database after createdb
failed and is excluded. Its effect lease check failed. With unique
database names and a successful createdb required for every attempt,
two of three additional runs passed. The third reproduced the timeout
with matching trace IDs on both sides.

For that last 4,222,182-byte response, Logic preparation took 12,015
microseconds and enqueue took 4,168 microseconds. Msg measured 34
microseconds in queue, four acquiring the connection and 502,897
waiting for the exchange, without a complete reply. Enqueue does not
establish socket write completion. The remaining investigation should
measure the writer drain, TLS transport, frame assembly and pending
response dispatch on the same trace. This does not identify a failing
component. The full integration suite and Phase 3 remain open.

### TCP TLS completion and directory reruns

The msgtrans TCP writer could report success after rustls accepted
the final plaintext, even when the socket had no room for the remaining
encrypted output. The regression test runs a 12 KiB payload through an
8 KiB duplex pipe with real TLS. Before the fix, the writer completed
successfully before the reader drained the pipe. At msgtrans 77fa68e
the write stays pending, the reader receives the exact frame without
any follow-up write, and a failing flush reports an I/O error. Flush is
covered by the original write deadline. The transport suite passed 205
tests with default features and 89 library tests with TCP alone.

Rebuilding the directory harness at privchat 3d6f41c with msgtrans
77fa68e and protocol 5d33d94, the remote moderation test passed on
five successive disposable PostgreSQL databases with lookup and timing
diagnostics enabled. Each trial included two 4,222,182-byte responses.
The caller observed 22.405 to 105.544 ms over ten complete responses.
The 500 ms deadline was unchanged. These observations show that the
specific transport fault is fixed and that the earlier integration
failure did not recur in this sample. They cannot attribute every old
timeout to this fault or establish production capacity or long-run
stability.

## Routed Raft SDK upload after failover

The two-group remote-routed crash stage gives each Msg candidate the same
test cluster's File opener settings. The serving Msg registers a dedicated
`msg-issuer` identity, distinct from the independent transfer harness.
The test requires its live lease before injection and includes that ninth
slot in the exact pre-replay comparison on the promoted PostgreSQL server.
The direct crash case still expects eight slots.

After the coordinator crash, PostgreSQL promotion, projection checks and
administrative join, the test requires a newer ready issuer generation.
It stops file-2 and waits for lease expiry, then runs the SDK chunked example
through Gate and checks a fresh sealed grant on file-1, matching callback,
resume, metadata and deduplication. Grant attempt counts account for the
sequence reservation observed immediately after promotion. The test restores
file-2 on its original volume and compares all voters before probing both
Gate catalogs and comparing all voters again.

A local run with frozen binaries from profile `phase3-20270101233607`
passed this extended sequence. The coordinator moved from 1 to 2. The
two-group applied positions agreed at [54, 17] before SDK upload, [59, 17]
after File recovery and [73, 23] after both Gate probes. This checks a new
upload after failover on one host. It leaves cross-host fencing, volume
loss and 24-hour stability unverified.

### Coordinator change during an SDK upload

The routed crash stage now also kills the replacement coordinator during
the new SDK upload while file-2 remains offline. A loopback relay holds
the first status query after contiguous writes to file-1. Before sending
that query to File it waits for a different serving Msg, a newer issuer
lease and both Gate pools in a later term. It compares the token digest
in memory across all requests and requires contiguous offsets, bytes on
both sides of the switch and successful completion. The SDK checks the
confirmed range, plaintext digest via get_url and both deduplication paths.
The relay does not log headers or store the token.

With the same frozen binary profile, the initial handoff was 1 to 2 and
the in-flight handoff was 2 to 3. Voter comparisons after upload and Gate
probes agreed at [60, 19] and [72, 27]. This is functional recovery with
an intentionally delayed status request. It neither bounds failover latency
nor exercises losing the volume that owns the partial upload.
