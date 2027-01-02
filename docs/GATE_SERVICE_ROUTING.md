# Single-region Gate routing registry

The [reviewed registry and contract](https://github.com/zoujiaqing/privchat-docs/blob/fe26c5a40b53cc67ab463c7c1a7a0abb21d73c83/spec/02-server/GATE_SERVICE_ROUTING_SPEC.md) define the target ingress. By default the split Gate sends client requests through Msg. The opt-in direct Logic pilot starts with `sticker/package/list` (94) and `sticker/package/detail` (95). It requires both `PRIVCHAT_GATE_CATALOG_RPC=1` on Gate and `PRIVCHAT_LOGIC_CATALOG_RPC=1` on Logic, a verified session and a negotiated method set.

### Selective SDK routing

The Rust SDK feature `rpc-route-v2` offers the public table with tag 0x93.
Gate confirms a nonempty intersection with tag 0x94. Only confirmed methods
use 0x91. Empty RPC metadata keeps the normal authenticated Msg path.
Nonempty RPC metadata must select a confirmed method. A failed marked call
never retries on Msg. Gate does not inspect the RPC body. A missing confirmation
keeps the original path. Strict v1 (0x90 and 0x92) still requires the entire
offer and closes the session on an unmarked RPC after confirmation.

Build the SDK accounts and chunked examples with `--features rpc-route-v2`.
After building split binaries and the native probe, run
`PRIVCHAT_TEST_GATE_CATALOG=1 PRIVCHAT_TEST_SELECTIVE_RPC=1 bash scripts/gate-msg-e2e.sh split --accounts-binary /absolute/path/to/accounts`.
The test checks three authenticated SDK privacy reads in the Logic channel
role's SQL log after the native probes finish, then verifies ordinary history
and read cursor calls.

### Optional public call capabilities

Set `PRIVCHAT_LOGIC_CATALOG_RTC=1` only on Logic instances that already serve the catalog and use the same call configuration and managed RTC settings as the compatibility path. Configure `PRIVCHAT_CALL_CONFIG` and `PRIVCHAT_CALL_MUTATION_DATABASE_URL`. The pool needs SELECT on the component, revision and settings columns of privchat_component_config. No RTC settings writer is needed for this read. Startup rejects missing prerequisites. The Gate discovery probe then reports three methods. Clients can offer any supported nonempty subset of IDs 1, 94 and 95.

Method 1 is `call/capabilities`. It uses a read-only transaction and the same shared configuration lock and public response builder as the existing Logic RPC. It exposes enabled, peer_enabled, livekit_enabled, audio_participant_limit, video_participant_limit, ringing_timeout_seconds and heartbeat_lease_seconds. No request parameter selects an administrative operation. Invalid configuration returns a generic service-unavailable response. Unset the RTC switch and restart Logic to withdraw method 1. Existing sessions pinned to a lost connection must renegotiate.

### Optional standalone blacklist writes

Upgrade Gate and Logic, enable contact checks and set
`PRIVCHAT_LOGIC_CATALOG_BLOCK_WRITE=1` on Logic to publish
`contact/blacklist/add` (22) and `contact/blacklist/remove` (23).
Use directory discovery and the standalone channel writer role in
`scripts/directory_fixture.py`. No message writer pool is required for these
methods. Keep the switch off for Raft.

The authenticated device selects the actor. Logic checks the active Msg
writer, locks the device and user pair, applies the existing relationship
command and verifies the directory leases and writer again before commit.
Personal assistant protection still applies. Both duplicate adds and
removing an absent entry succeed. After an unknown outcome check method 25
before deciding whether to repeat a change. To withdraw these methods unset
the write switch, restart Logic and reconnect clients.

### Optional standalone contact lists

With catalog RPC enabled, set `PRIVCHAT_LOGIC_CATALOG_CONTACT_LISTS=1`
on standalone Logic to publish `contact/friend/pending` (19) and
`contact/blacklist/list` (24). This is independent of the contact check
switch. Keep it off with a regional planner or where lists may exceed
1,024 rows or 65,536 encoded bytes. Exceeding either limit returns
`PayloadTooLarge` without partial data or automatic retry through Msg.

The channel primary must allow reads of device sessions, friendships,
public applicant profile fields and blacklist entries. Logic verifies those
permissions at startup. Each request reads the session and list in one SQL
statement. Pending applications include applicant profiles without a
separate lookup per applicant. To withdraw both methods unset the switch,
restart Logic and reconnect clients.

### Optional standalone contact checks

Enable the catalog on Gate and Logic, then set
`PRIVCHAT_LOGIC_CATALOG_CONTACTS=1` on Logic to publish
`contact/friend/check` (20) and `contact/blacklist/check` (25).
Use the standalone primary in `PRIVCHAT_CHANNEL_DATABASE_URL`.
Logic checks read permissions at startup and rejects this switch with a
regional planner. The existing channel role in the test fixture suffices.

Each query verifies the authenticated device and its active session version
in the same SQL statement as the relationship check. A friendship is active
if either direction has status 1. The blacklist query only reports whether
the caller blocked the peer. The body cannot override the authenticated user.
Missing sessions and database failures return errors. Relationship writes stay on Msg by default. To withdraw both methods, unset the switch,
restart Logic and reconnect clients.

### Optional standalone push registration

For method 73 (`device/push/update`), every deployment now requires the
canonical UUID of the current authenticated device. Requests targeting a
different device fail with InvalidParams. A client changing registration
must use the session on that device.

Upgrade Gate, Msg and Logic. Enable method 74, configure directory discovery
and the standalone `PRIVCHAT_MESSAGE_COMMIT_DATABASE_URL` writer and set
`PRIVCHAT_LOGIC_CATALOG_PUSH_UPDATE=1` on Logic. Raft keeps the Msg path.

With direct push status enabled, set `PRIVCHAT_LOGIC_CATALOG_CALL_UNREGISTER=1`
to publish `call/push/unregister` (111). An empty object removes the current
device binding and cancels pending deliveries in one channels transaction.
Add `PRIVCHAT_LOGIC_CATALOG_CALL_REGISTER=1` for registration (110) only
when Logic has `PRIVCHAT_CALL_PUSH_CONFIG`, `PRIVCHAT_CALL_MUTATION_DATABASE_URL`
and `PRIVCHAT_CALL_CONFIG` with `push.enabled` set. Match Msg's provider and
delivery settings on every Logic instance. Registration checks local provider
support and live RTC capabilities before the device transaction. Without this
flag Msg handles registration. Both direct methods exclude Raft deployments.
Logic locks the bound device, updates the registration and reads the account
flag in the same transaction. The device revision advances on each successful
update. Omitting a token preserves the stored value. The reply contains
only the device ID, armed flag and account flag. After an uncertain outcome
read method 74 before deciding on a new update. To withdraw direct updates
unset the switch, restart Logic and reconnect clients.

### Optional standalone push status

With the standalone catalog enabled, set `PRIVCHAT_LOGIC_CATALOG_PUSH_STATUS=1`
on Logic to publish `device/push/status` (74). The channel primary needs
device session reads plus the following registration columns.

```sql
GRANT SELECT(id,user_id,device_id,platform,vendor,apns_armed,connected,push_token)
ON privchat_user_devices TO channel_writer;
```

Logic verifies permissions on startup. One query checks the calling session,
filters the owner's registrations and computes the account flag over all
registrations. Tokens are used only in the filter. An explicit device ID
can return a disabled registration, while the list includes only enabled
registrations with a token and recognized vendor. The connected field is
the stored push state. Use `device/list` through Msg for live presence.
Encoded responses over 64 KiB return `PayloadTooLarge`. This switch is
independent of preference reads and is rejected with a regional planner.
Unset the switch, restart Logic and reconnect to withdraw the method.

### Optional standalone push preference read

With the catalog enabled at both ends, set `PRIVCHAT_LOGIC_CATALOG_PUSH=1`
on Logic to publish `device/push/preference/get` (75). The standalone channel
primary needs access to device sessions. For the fixture's channel role,
the additional permission is
`GRANT SELECT(user_id,setting_key,value_json) ON privchat_user_settings TO channel_writer`.
A single query checks the authenticated session and reads its owner's
`notifications.push` row. Missing settings use product defaults. A revoked
session or database error fails the read. By default method 76 stays on Msg.
Logic rejects the switch with a Raft planner. This switch is independent of
the RTC and privacy switches.

### Optional standalone push preference update

Upgrade all Gates and Logic instances before setting
`PRIVCHAT_LOGIC_CATALOG_PUSH_WRITE=1`. This requires the push read switch,
directory-discovered Msg and the standalone `PRIVCHAT_MESSAGE_COMMIT_DATABASE_URL`
writer role. Use the existing message writer grants in `scripts/directory_fixture.py`.
The channel reader needs no additional write privileges. The switch adds
`device/push/preference/update` (76). Keep it disabled for Raft.

Gate supplies the Msg node and directory generation from the bound link.
Logic checks the active PostgreSQL writer, locks the authenticated device,
merges only supplied fields, then checks both directory grants and writer
ownership before committing. On a lost reply, read the current preference
before deciding whether to submit a new change. Gate never retries a write
on another service. To withdraw this method unset the switch, restart Logic
and reconnect clients.

### Optional standalone privacy read

With the catalog enabled at both ends, set `PRIVCHAT_LOGIC_CATALOG_PRIVACY=1`
only for standalone channel storage (`PRIVCHAT_CHANNEL_DATABASE_URL`).
Logic publishes `account/privacy/get` (83) and rejects startup with this switch
if a regional planner is configured. The primary must permit reading device
identity, session state and version, and the user's privacy settings.
One SQL statement checks the authenticated device and reads its owner's settings.
The request body cannot select another account. By default method 84 stays on the Msg path.

A client can offer 83 alone or with other published methods. The server never
retries a confirmed read via Msg. To withdraw the method, disable privacy writes and reads,
restart Logic and reconnect the client to negotiate again.

### Optional standalone privacy update

Upgrade Gate, Msg and Logic together. With method 83 enabled, set
`PRIVCHAT_LOGIC_CATALOG_PRIVACY_WRITE=1` on Logic to publish
`account/privacy/update` (84). Use directory discovery and the same
`PRIVCHAT_MESSAGE_COMMIT_DATABASE_URL` writer grants as method 76.
Push routing can remain disabled. Keep direct privacy routing off for Raft.

Logic applies the patch to the authenticated account under the same session
and writer checks as method 76. It also checks the active Msg writer's
privacy permission (marker -2) before applying the patch and again before
commit. Older writers lack this permission. Missing permission or a local
freeze returns a retryable error without committing the update.

For maintenance, drain writes, set `PRIVCHAT_PRIVACY_WRITES_FROZEN=1`
on Msg and Logic and restart both. The switch is cached per process.
Unset it and restart both to resume. If a reply is lost, read method 83
before deciding whether to submit a new patch. To withdraw only method 84,
unset the write switch, restart Logic and reconnect clients.

## Registry generation

Run `python3 scripts/generate_gate_routes.py --check` with the docs and protocol repositories alongside the server. After reviewing any registry change, run the same command without `--check` and commit the generated table. Ordinary Cargo builds only read the checked-in Rust source.

The table identifier is the lowercase SHA-256 of canonical JSON containing an array of the message rows followed by the RPC rows as two nested arrays. Each row is an object of CSV header to string value. Sort each array by numeric ID, sort object keys lexically, use ASCII strings, no whitespace outside strings and no trailing newline. Include downlink and retired rows in the identifier.

Only pin the table after both endpoints negotiate the same identifier and capability. Check packet direction before calling `Table::request`. Its result selects an ingress only. A target must call `Table::check_rpc` on the decoded method and enforce its own authorization before execution. Responses belong to their pending request. Never fall back to another service after dispatch.

## Registering handlers

Declare each method once in [rpc.csv](https://github.com/zoujiaqing/privchat-docs/blob/fe26c5a40b53cc67ab463c7c1a7a0abb21d73c83/governance/gate-routing/rpc.csv). Choose the service responsible for accepting the request and returning the result. Review ordinary business APIs for Logic and operations requiring the authoritative message timeline for Msg. Every row needs an explicit service. Gate must never infer it from a path prefix, numeric range or missing entry.

| Stable ID | Route | Domain | Service | Direction |
|---|---|---|---|---|
| 46 | `message/pin` | message | logic | request |
| 48 | `message/history/get` | message | msg | request |

From the docs checkout, run `python3 governance/gate-routing/check.py --add group/example --domain group` to preview a row. Review the suggested owner before appending it. Pass `--service msg` for a Msg method. Keep IDs stable and retain retired rows. Validate with `python3 governance/gate-routing/check.py --base origin/main` before merging and regenerate the server table as described above.

The generator emits method constants for request declarations. Use one of these constants at each binding site.

```rust
router.register(methods::SYNC_SUBMIT, submit_handler).await?;
router.register(methods::FILE_GET_URL, get_url_handler).await?;
```

Handlers bind to a private startup table. Duplicate binding fails initialization. Only a completed table replaces the live table. A request clones its handler under the read lock and runs it after releasing the lock. A legacy Msg or monolith may host both services. Use `candidates(service)` to enumerate bound protocol methods for a service before applying the negotiated allowlist. Legacy-only bindings are callable by the existing dispatcher but have no negotiated ID lookup.

At the initial migration, 110 handlers are bound, including six legacy strings. The six declared but unbound methods are account/profile/get, channel/broadcast/create, channel/broadcast/list, channel/broadcast/subscribe, channel/content/list and channel/content/publish. The call/state notification has no request handler.

## Dispatch cost

The generator assigns a dense process-local slot to every request, including legacy bindings. Never store or transmit slot numbers. A router allocates one optional binding per slot at initialization. Compatibility calls match the exact path before locking. Direct calls select a slot by stable ID and check its path, service and current admission together under the read lock. Unknown keys cannot add entries. Both paths release the lock before invoking a handler.

Run `cargo run --locked --release -p privchat-internal --example registry_lookup` for the lookup microbenchmark. It compares standard string hashing, generated path matching and ID dispatch with exact path verification using one and four readers. Reported medians divide elapsed wall time by aggregate lookups across readers. They include thread startup and exclude registry locking, authorization, decoding, handler execution and network IO. Use separate end-to-end tests for RPC latency.

### Negotiated method membership

The same example measures membership in the two-sticker set and a synthetic
publication containing all 95 protocol requests owned by Logic. A large
synthetic publication does not imply that all handlers are available.
Each publication and negotiated session keeps the canonical sorted IDs for
negotiation and a bitmap for frame checks. Its size follows the maximum
eligible wire ID, currently two 64-bit words (16 extra bytes per negotiated
session). Gaps and out-of-range IDs never match. Gate still validates the
negotiated binding and Logic still validates the exact path and live grant.

A local Apple Silicon release build with LTO off and 16 codegen units gave
these medians over five runs of seven samples each during other builds.
Each cell shows elapsed nanoseconds per aggregate lookup, sorted search
followed by bitmap. Misses include holes and IDs outside the bitmap.

| Published IDs | Readers | Cycling hits | Single hot ID | Misses |
|---:|---:|---:|---:|---:|
| 2 | 1 | 2.58 → 1.16 | 1.59 → 1.10 | 1.26 → 0.95 |
| 2 | 4 | 0.56 → 0.54 | 0.78 → 0.58 | 0.75 → 0.60 |
| 95 | 1 | 4.35 → 0.95 | 4.43 → 1.40 | 6.59 → 1.10 |
| 95 | 4 | 1.86 → 0.50 | 1.98 → 0.58 | 1.99 → 0.64 |

The two-ID four-reader cycling case varied in direction across runs.
The strongest evidence is for the larger set. This measures membership
alone and excludes negotiation, database checks and end-to-end throughput.

## Gate session lookup

The split Gate uses a sharded session map with randomized hashing. A request holds an immutable origin revision across the network call. The Gate reads the current QUIC peer per request and keeps that address change local to the frame. TCP and WebSocket entries do not retain the transport connection info. An unchanged reply validates the revision using a shared read lock. A binding or admission change replaces the revision and negotiated capability together under an exclusive shard lock. An in-flight reply cannot cross a remove/reinsert or an A → B → A identity change, even if every field matches again. Delivery replies check the same revision.

Run `cargo test --locked --release -p privchat-gate --bin privchat-gate sessions::tests::lookup_cost -- --ignored --nocapture`. The benchmark alternates implementations across seven rounds per case. It includes a reply binding clone, request snapshot, reply check, optional binding update and thread startup. It excludes wire decoding, connection-pool locks, scheduling of async tasks and network IO.

One local run with 4,096 sessions during other builds gave the following median elapsed nanoseconds per operation across all workers. Use a quiet host and multiple runs to evaluate small differences.

| Workload | Previous | Snapshot |
|---|---:|---:|
| Single reader, distributed | 358.25 | 171.62 |
| Four readers, distributed | 305.55 | 88.76 |
| Four readers, same session | 229.67 | 234.63 |
| Four readers, distributed, new epoch every 16 passes | 361.05 | 150.28 |

The single hot session case showed a small regression. This benchmark alone cannot establish a throughput or tail latency guarantee.

## Upstream link ownership

The same revision holds the exact Msg connection selected at admission. The pool still coordinates discovery, registration and topology changes. Ordinary frames borrow the pinned connection and check its deadline before dispatch and again on reply. A newer term retires previous leases before publishing a replacement. A zero deadline is permanent. Heartbeat renewal uses compare-and-exchange so it cannot overwrite concurrent retirement. Inbound delivery, close and removal use object identity, including when the new upstream reports the same numeric generation.

Run `cargo test --locked --release -p privchat-gate --bin privchat-gate upstream_lookup_cost -- --ignored --nocapture`. This isolates an upstream lookup and reply check in a stable single-link pool, starting with a session already resolved. One local run measured 100.97 to 53.01 ns per pair with one reader and 287.46 to 14.64 ns per pair with four readers. The latter divides wall time by aggregate operations. Both variants sample the lease clock twice. The comparison excludes session lookup, network traffic, control-plane writes and handler execution. The separate four-reader hot-session benchmark still showed contention (267.80 vs 290.58 ns per operation).

## Msg session lookup and offline delivery

The Msg session manager evaluates the token scope and refreshes activity
under one write guard. Rejected requests do not extend the session.
Inbound dispatch reads the scope and sender from the same revision. The
send and submit paths project the necessary identity or version without
cloning the full token. They retain the device and version checks at the
existing authorization boundaries. No guard spans network or storage IO.

The user index stores session IDs only. Binding, replacement, logout and
expiry update it under the primary table lock. Offline delivery snapshots
each matching session ID and its own client PTS from the primary rows.
Lookup work scales with the user's sessions. The index adds one entry per
numeric user and one ID per indexed connection. Global expiry still scans
the primary table. The concurrency regression exercises eight tasks binding
and removing shared session IDs and compares every indexed user with the
primary table after the tasks finish.
