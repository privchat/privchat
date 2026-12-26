# Raft wire bindings

PrivChat compiles these Rust sources directly. No schema compiler, build script,
downloaded executable or host-specific generated directory is required for Raft.
The application protocol still uses FlatBuffers.

These sources derive from TiKV's [raft-proto 0.7.0](https://crates.io/crates/raft-proto/0.7.0)
under [Apache-2.0](../../LICENSE). The crate archive SHA-256 is
`fb6884896294f553e8d5cfbdb55080b9f5f2f43394afff59c9f077e0f4b46d6b`.
The upstream `proto/eraftpb.proto` SHA-256 is
`38d60739b53fb12f31617a376329c10309d9529ab85bfb2080776f3174deb9e8`.

The workspace patches this crate only. The manifest keeps the Prost codec and
drops build dependencies. The library includes the existing 0.7.0 Rust output
from the Phase 3 build in `src/protos` instead of reading OUT_DIR. The upstream
Raft algorithm, field numbers, enum values and WAL format are unchanged.

When updating raft-rs, review the pinned bindings and the upstream schema as
one change. Verify that the workspace still resolves the local crate, run the
wire compatibility tests, replay prior WAL data and verify rejection of mismatched peer frames
before deploying. Never regenerate bindings during the build.
