# Single-region Gate routing registry

The [reviewed registry and contract](https://github.com/zoujiaqing/privchat-docs/blob/7cdf1d9d0fdb997b47c4d0a7d31e6e773d4c1a70/spec/02-server/GATE_SERVICE_ROUTING_SPEC.md) define the target ingress. By default the split Gate sends client requests through Msg. The opt-in direct Logic pilot covers only `sticker/package/list` (94) and `sticker/package/detail` (95). It requires both `PRIVCHAT_GATE_CATALOG_RPC=1` on Gate and `PRIVCHAT_LOGIC_CATALOG_RPC=1` on Logic, a verified session and a fully supported client offer. A full-table offer stays on the compatibility path without a partial acknowledgement.

Run `python3 scripts/generate_gate_routes.py --check` with the docs and protocol repositories alongside the server. After reviewing any registry change, run the same command without `--check` and commit the generated table. Ordinary Cargo builds only read the checked-in Rust source.

The table identifier is the lowercase SHA-256 of canonical JSON containing an array of the message rows followed by the RPC rows as two nested arrays. Each row is an object of CSV header to string value. Sort each array by numeric ID, sort object keys lexically, use ASCII strings, no whitespace outside strings and no trailing newline. Include downlink and retired rows in the identifier.

Only pin the table after both endpoints negotiate the same identifier and capability. Check packet direction before calling `Table::request`. Its result selects an ingress only. A target must call `Table::check_rpc` on the decoded method and enforce its own authorization before execution. Responses belong to their pending request. Never fall back to another service after dispatch.

## Registering handlers

Declare each method once in [rpc.csv](https://github.com/zoujiaqing/privchat-docs/blob/7cdf1d9d0fdb997b47c4d0a7d31e6e773d4c1a70/governance/gate-routing/rpc.csv). Choose the service responsible for accepting the request and returning the result. Review ordinary business APIs for Logic and operations requiring the authoritative message timeline for Msg. Every row needs an explicit service. Gate must never infer it from a path prefix, numeric range or missing entry.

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
