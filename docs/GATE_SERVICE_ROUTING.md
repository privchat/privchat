# Single-region Gate routing registry

The [reviewed registry and contract](https://github.com/zoujiaqing/privchat-docs/blob/a8ce45dd7b025464274134ee436397cb7ffb5d9b/spec/02-server/GATE_SERVICE_ROUTING_SPEC.md) define the target ingress. The split Gate currently sends client requests through Msg. This module alone does not enable direct Logic traffic.

Run `python3 scripts/generate_gate_routes.py --check` with the docs and protocol repositories alongside the server. After reviewing any registry change, run the same command without `--check` and commit the generated table. Ordinary Cargo builds only read the checked-in Rust source.

The table identifier is the lowercase SHA-256 of canonical JSON containing an array of the message rows followed by the RPC rows as two nested arrays. Each row is an object of CSV header to string value. Sort each array by numeric ID, sort object keys lexically, use ASCII strings, no whitespace outside strings and no trailing newline. Include downlink and retired rows in the identifier.

Only pin the table after both endpoints negotiate the same identifier and capability. Check packet direction before calling `Table::request`. Its result selects an ingress only. A target must call `Table::check_rpc` on the decoded method and enforce its own authorization before execution. Responses belong to their pending request. Never fall back to another service after dispatch.
