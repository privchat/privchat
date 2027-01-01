# Single-region Gate routing registry

The [reviewed registry and contract](https://github.com/zoujiaqing/privchat-docs/blob/ad02a053d0f05f63969a82dfaf52634f75d5d4f2/spec/02-server/GATE_SERVICE_ROUTING_SPEC.md) define the target ingress. The split Gate currently sends client requests through Msg. This module alone does not enable direct Logic traffic.

Run `python3 scripts/generate_gate_routes.py --check` with the docs and protocol repositories alongside the server. After reviewing any registry change, run the same command without `--check` and commit the generated table. Ordinary Cargo builds only read the checked-in Rust source.

The table identifier is the lowercase SHA-256 of canonical JSON containing an array of the message rows followed by the RPC rows as two nested arrays. Each row is an object of CSV header to string value. Sort each array by numeric ID, sort object keys lexically, use ASCII strings, no whitespace outside strings and no trailing newline. Include downlink and retired rows in the identifier.

Only pin the table after both endpoints negotiate the same identifier and capability. Check packet direction before calling `Table::request`. Its result selects an ingress only. A target must call `Table::check_rpc` on the decoded method and enforce its own authorization before execution. Responses belong to their pending request. Never fall back to another service after dispatch.

## Registering handlers

Declare the domain and owner in the registry. Only a registered request has a generated constant. Use one of these constants at each binding site.

```rust
router.register(methods::SYNC_SUBMIT, submit_handler).await?;
router.register(methods::FILE_GET_URL, get_url_handler).await?;
```

Handlers bind to a private startup table. Duplicate binding fails initialization. Only a completed table replaces the live table. A request clones its handler under the read lock and runs it after releasing the lock. A legacy Msg or monolith may host both services. Use `candidates(service)` to enumerate bound protocol methods for a service before applying the negotiated allowlist. Legacy-only bindings are callable by the existing dispatcher but have no negotiated ID lookup.

At the initial migration, 110 handlers are bound, including six legacy strings. The six declared but unbound methods are account/profile/get, channel/broadcast/create, channel/broadcast/list, channel/broadcast/subscribe, channel/content/list and channel/content/publish. The call/state notification has no request handler.
