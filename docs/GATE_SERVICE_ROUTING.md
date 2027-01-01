# Single-region Gate routing registry

The [reviewed registry and contract](https://github.com/zoujiaqing/privchat-docs/blob/61e7ebb914cd19f04ce5a94b78419c9397c574f5/spec/02-server/GATE_SERVICE_ROUTING_SPEC.md) define the target ingress. By default the split Gate sends client requests through Msg. The opt-in direct Logic pilot covers only `sticker/package/list` (94) and `sticker/package/detail` (95). It requires both `PRIVCHAT_GATE_CATALOG_RPC=1` on Gate and `PRIVCHAT_LOGIC_CATALOG_RPC=1` on Logic, a verified session and a fully supported client offer. A full-table offer stays on the compatibility path without a partial acknowledgement.

Run `python3 scripts/generate_gate_routes.py --check` with the docs and protocol repositories alongside the server. After reviewing any registry change, run the same command without `--check` and commit the generated table. Ordinary Cargo builds only read the checked-in Rust source.

The table identifier is the lowercase SHA-256 of canonical JSON containing an array of the message rows followed by the RPC rows as two nested arrays. Each row is an object of CSV header to string value. Sort each array by numeric ID, sort object keys lexically, use ASCII strings, no whitespace outside strings and no trailing newline. Include downlink and retired rows in the identifier.

Only pin the table after both endpoints negotiate the same identifier and capability. Check packet direction before calling `Table::request`. Its result selects an ingress only. A target must call `Table::check_rpc` on the decoded method and enforce its own authorization before execution. Responses belong to their pending request. Never fall back to another service after dispatch.

## Registering handlers

Declare each method once in [rpc.csv](https://github.com/zoujiaqing/privchat-docs/blob/61e7ebb914cd19f04ce5a94b78419c9397c574f5/governance/gate-routing/rpc.csv). Choose the service responsible for accepting the request and returning the result. Review ordinary business APIs for Logic and operations requiring the authoritative message timeline for Msg. Every row needs an explicit service. Gate must never infer it from a path prefix, numeric range or missing entry.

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
