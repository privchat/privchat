# PrivChat

[Website](https://privchat.dev/) · [Deployment options](https://privchat.dev/server/) · [Protocol and architecture](https://privchat.dev/architecture/)

[English](README.md) | [简体中文](README.zh-Hans.md)

A high-performance, secure instant messaging server built with Rust.

## 🎯 Vision

PrivChat aims to build a **secure, high-performance, feature-complete** modern instant messaging system with a Telegram-like user experience while keeping the architecture simple and maintainable.

### Core Goals

- 🔒 **Attachment encryption at rest** uses server-managed keys. Message E2EE is planned.
- ⚡ **Regional high availability** uses multiple Gates and Raft voters. See the [local soak and failover results](reports/regional-raft.md) for workloads and limitations.
- 🌍 **Distributed ingress** lets Gates in multiple locations serve one Msg region. Multi-region writes are planned.
- 🎨 **User Friendly**: Intuitive, feature-rich, smooth experience
- 🔧 **Developer Friendly**: Clear architecture, complete documentation, easy to extend

### Design Principles

1. **Local-First Architecture**: Client-first, offline-capable, incremental sync
2. **Actor Model**: Isolated concurrency, consistency guarantees, reduced complexity
3. **Multi-Protocol Support**: Unified abstraction for TCP/WebSocket/QUIC
4. **Modular Design**: Clear layering, single responsibility, testable
5. **Production Ready**: Full monitoring, logging, disaster recovery
6. **Security First**: Mitigate attacks, protect user assets, learn from WeChat’s security design

### Security Design Principle

#### 🚫 No Message Editing

**Security rationale**:
- ❌ **Telegram lesson**: Message editing was abused to alter USDT addresses and steal user funds
- ❌ **Trust**: Editable history undermines authenticity and immutability
- ❌ **Financial risk**: Editing is a major risk for transfers, payments, contracts

**Alternative** (inspired by WeChat):
- ✅ **Revoke + Resend**: Users can revoke messages (within 2 minutes), edit locally, then resend
- ✅ **Explicit marker**: Revoke leaves a system line like “XXX recalled a message”
- ✅ **Time limit**: 2-minute revoke window to prevent long-term tampering
- ✅ **Audit trail**: Server may keep audit logs of revoked messages (enterprise)

**Philosophy**:
> Message immutability matters more than edit convenience. Prefer revoke-and-resend over giving attackers a way to tamper.

## 💡 What you actually get today

*Separate from the Vision above, which describes where this is going. Everything below
is in the code now and can be checked by reading it.*

| | Why it matters |
|---|---|
| **Single-process default** | Rust, no JVM or runtime to install. Migrations are compiled into the binary — `privchat migrate` cannot drift from the build. |
| **Messages cannot be edited** | Not a missing feature, a deliberate one. Telegram's edit function was abused to swap USDT addresses after the fact; an immutable history removes that class of fraud outright. Use revoke-and-resend. |
| **Attachments encrypted at rest** | Per-file content key, sealed objects. `file/get_url` releases the key only to members authorized for that channel, and every release is authorized against the message the file is bound to. |
| **Resumable chunked upload with instant re-send** | Per-part digests and geometry-based accounting. Re-sending a file the server already has transfers zero bytes, claimed by content digest. |
| **Telegram-style `pts` incremental sync** | Per-channel sequence numbers, gap detection, commit log. Clients resume from where they stopped instead of re-pulling history. |
| **Bring your own storage** | Local FS plus anything speaking the S3 API — AWS S3, Aliyun OSS, Tencent COS, MinIO, Garage — through OpenDAL, configured per storage source. Not locked to one vendor. |
| **9 push vendors out of the box** | APNs, FCM, HMS, Xiaomi, Oppo, Vivo, Lenovo, ZTE, Meizu — the ones that actually matter for Android in China, where FCM does not reach. |
| **Three first-party SDKs** | Rust (core), TypeScript, Kotlin Multiplatform — sharing one protocol definition, so the wire format cannot drift per platform. |
| **RPC modules** | Account, message, group, friend, channel, sync, file, device, presence, QR, sticker, blacklist, bot. |

## Global Gateway Server nodes and a regional Raft Message Server cluster

**Cost-effective target deployment** uses multiple Gates, one Msg, one
Logic and multiple File nodes in one region. Msg and Logic can share a
host as separate processes. Place File nodes in separate failure domains
and scale attachment bandwidth independently of Gate connections.

Both independent executables are available. Configure [registration and remote
services](reports/embedded-roles.md) explicitly. Msg still needs PostgreSQL.
Remote projection and remote moderation require registered Raft voters, so
the single-Msg layout retains those responsibilities locally. The diagram
below focuses on Gate and Msg.

| Deployment | Processes | When to use it |
|---|---|---|
| Standalone (default) | `privchat` | Start locally with one process for connections and messaging. Writes use PostgreSQL transactions. |
| Distributed ingress (compatibility mode) | Multiple `privchat-gate` nodes and one `privchat-msg` | Put entry points near users and scale connection capacity independently of the message writer. |
| Split services | Multiple Gates, one Msg, one Logic and multiple File nodes | Scale file traffic independently. Keep Raft-only features disabled. |
| Regional Raft (experimental) | Multiple Gates and 3, 5 or 7 voting Msg nodes with optional independent Logic and File services | Exercise quorum commits, failover, shard migration and recovery in an isolated environment. |

```text
 Native (QUIC/TCP)    Web (WSS via proxy)
        |                     |
     Gate A                Gate B          ... Gate N
        +----- msgtrans TLS --+------------------+
                              |
                  Msg coordinator (one region)
                     /                  \
           Raft groups + WAL       PostgreSQL + Redis
```

**Global ingress.** The diagram shows a cluster. Place Gates in separate cities and direct clients through your DNS, load balancer or endpoint list. Operators provide routing and connectivity to Msg. Each Gate has its own registration secret, verifies the Msg public key pin and uses one active bidirectional link for requests and device delivery. Gates need no database credentials, cast no votes and allocate neither message IDs nor channel PTS. All ingress sites currently serve one Msg region. Cross-region replication, automatic regional failover and active-active regional writes remain future work.

**Commit and recovery.** Msg owns authorization, deduplication, ordering and delivery. Each voter has a private native WAL. For Raft-backed operations the leader acknowledges a write after a durable majority commit and ordered application. PostgreSQL projections can catch up asynchronously. Writes stop without quorum. A coordinator change disconnects sessions. The new coordinator must establish its term, acquire the PostgreSQL writer lock and catch up before accepting Gates. SDKs reauthenticate, reuse the original idempotency key for uncertain writes and resume from PTS.

[Embedded Logic and File responsibilities and test commands](reports/embedded-roles.md)

### Deployment targets

| Target | Topology | Scope |
|---|---|---|
| Monolith | One `privchat` process embedding all four roles | Single-host use |
| Distributed test | Multiple Gate, one Msg, one Logic and multiple File processes | Single Region integration without Raft |
| Single Region Raft production target | Multiple Gate, three Msg voters by default, redundant Logic and File, PostgreSQL HA | Pending joint acceptance and storage isolation |
| Multi Region | Deferred | Implementation has not started |

Gate and Msg alone are an internal link fixture. Distributed releases require
all four services. Older results from link fixtures cover only their tested paths.

**Build paths.** Complete the sibling checkout and database preparation below first. Use `flatc` for the application protocol. Raft compiles [checked-in Rust bindings](vendor/raft-proto/README.md) directly. Choose one server build with the build schema in `DATABASE_URL`. The default `cargo build --release` selects only the monolith. Building the split executables does not certify independent business operation. See [Phase 3 status](reports/embedded-roles.md).

| Build | Release binaries |
| --- | --- |
| `bash scripts/build-server.sh monolith` | `target/monolith/release/privchat` |
| `bash scripts/build-server.sh split` | `target/split/release/` → `privchat-gate`, `privchat-msg`, `privchat-logic`, `privchat-file` |

For a new split deployment, run `target/split/release/privchat-msg generate-config config.toml`
in an empty private directory. This generates fresh secrets and local test TLS
material without starting Msg. Keep existing configuration and production
certificates when upgrading.

Before starting services, set `DATABASE_URL` to the target PostgreSQL database
using a migration account. Run `target/monolith/release/privchat migrate` for
the monolith or `target/split/release/privchat-logic migrate` for split deployments.
Both commands use the same embedded migrations and ledger. The Logic command
reads the environment directly and exits without starting a listener.

Run offline maintenance on a stopped standalone database with `DATABASE_URL`
set in the Logic environment. Both binaries accept the same job options.
Regional databases allow only verification and dry runs for these jobs.
A failed reference audit exits nonzero even if the insert phase succeeded.

```sh
target/split/release/privchat-logic backfill-media-refs --verify-only
target/split/release/privchat-logic backfill-media-refs --batch-size 1000 --since 0
target/split/release/privchat-logic backfill-privacy-settings --input privacy.jsonl --dry-run
```

Apply [migration 018](crates/privchat-logic/migrations/README.md#database-identity-for-logic-pools)
on the application database and any separate directory database before
starting the upgraded monolith, Msg or Logic. Use the individual service credentials
for normal operation. Apply [migration 019](crates/privchat-logic/migrations/README.md#call-effect-leases)
before enabling the independent Logic call effect worker.

1. Follow the [split deployment guide](docs/GATE_MSG.md) and [Gate example](gate.example.toml). Set `PRIVCHAT_MSG_BIND` and `PRIVCHAT_GATE_KEYS` on Msg. Give each Gate only its own `PRIVCHAT_GATE_SECRET`. Start the Logic directory and provision separate identities for Msg, File and Gate. Discover Msg from Logic, verify pins and confirm registration before routing traffic. The static Msg seeds in the Gate example are for isolated link tests.
2. The [regional Raft runbook](docs/REGIONAL_RAFT.md) and [sample configuration](raft.example.toml) cover `PRIVCHAT_RAFT_CONFIG`, `PRIVCHAT_RAFT_KEYS`, online voter replacement, snapshots, archives and restore. Set `PRIVCHAT_RAFT_BOOTSTRAP=1` only when initializing a new cluster. Use a separate database for trials. Ordinary mode refuses a Raft-bound database. Leave Redis multi mode disabled.
3. Provide independent HA and backups for PostgreSQL, Redis and object storage. The Raft log covers only part of the business state. Keep a matching consistent database backup, logs and archives. Measure WAN latency, reconnects, slow consumers and recovery time on your own topology.

**Test evidence** — [historical monolith and Gate link checks](reports/gate-msg-acceptance.md) · [capacity](reports/gate-msg-capacity.md) · [Raft fault tests](reports/regional-raft.md) · [native WAL reruns](docs/REGIONAL_RAFT.md#本机复验). Loopback tests cannot establish global capacity. Older SQLite results apply only to that storage engine.

**Related services.** [Call control](docs/CALL_SERVER.md) supports configured WebRTC direct calls and LiveKit SFU groups. [Offline ringing](docs/CALL_PUSH_DELIVERY.md) requires provider setup and device acceptance. Message-body E2EE, cross-region disaster recovery and production soak tests remain open.

### Optional Gate to Logic catalog check

On an isolated single-region deployment, set `PRIVCHAT_LOGIC_CATALOG_RPC=1` on
`privchat-logic --reads` with a configured planner or channel pool that can read
device sessions on the primary. The directory and application pools must pass the
database identity check. Use a registered Gate with a directory client certificate
and set `PRIVCHAT_GATE_RPC_PROBE=1` on Gate. The startup probe reports two methods
(94 and 95) on a basic catalog instance and zero by default. For an instance
with matching call configuration, [enable the optional public RTC read](docs/GATE_SERVICE_ROUTING.md#optional-public-call-capabilities)
with `PRIVCHAT_LOGIC_CATALOG_RTC=1`. This adds `call/capabilities` (1) and
brings the probe count to three. Call control remains on the Msg path.

For a standalone Msg with a channel primary, set
`PRIVCHAT_LOGIC_CATALOG_PRIVACY=1` to add
[authenticated privacy reads](docs/GATE_SERVICE_ROUTING.md#optional-standalone-privacy-read).
Enable [push preference reads](docs/GATE_SERVICE_ROUTING.md#optional-standalone-push-preference-read)
independently with `PRIVCHAT_LOGIC_CATALOG_PUSH=1`. With RTC, privacy and push
enabled the probe reports five methods. After upgrading Gate and Logic,
`PRIVCHAT_LOGIC_CATALOG_PUSH_WRITE=1` adds a sixth method for
[standalone preference updates](docs/GATE_SERVICE_ROUTING.md#optional-standalone-push-preference-update).
With privacy reads enabled, upgrade Gate, Msg and Logic and set
`PRIVCHAT_LOGIC_CATALOG_PRIVACY_WRITE=1` to add a seventh method for
[privacy updates](docs/GATE_SERVICE_ROUTING.md#optional-standalone-privacy-update).
Set `PRIVCHAT_LOGIC_CATALOG_CONTACTS=1` independently on standalone Logic
to publish [friendship and blacklist checks](docs/GATE_SERVICE_ROUTING.md#optional-standalone-contact-checks)
(20 and 25). The [contact list switch](docs/GATE_SERVICE_ROUTING.md#optional-standalone-contact-lists)
adds methods 19 and 24 for deployments with bounded lists. Add [blacklist writes](docs/GATE_SERVICE_ROUTING.md#optional-standalone-blacklist-writes)
with `PRIVCHAT_LOGIC_CATALOG_BLOCK_WRITE=1` after enabling contact checks.
Enable [device push status](docs/GATE_SERVICE_ROUTING.md#optional-standalone-push-status)
with `PRIVCHAT_LOGIC_CATALOG_PUSH_STATUS=1`. With status enabled, add
[current-device updates](docs/GATE_SERVICE_ROUTING.md#optional-standalone-push-registration)
with `PRIVCHAT_LOGIC_CATALOG_PUSH_UPDATE=1`. With direct push status enabled,
`PRIVCHAT_LOGIC_CATALOG_CALL_UNREGISTER=1` adds current-device call push
removal. The standard split probe reports sixteen methods. Enabling
`PRIVCHAT_LOGIC_CATALOG_CALL_REGISTER=1` with a matching local call push
provider and RTC configuration adds registration (110).
Every deployment requires `device/push/update` to name the authenticated device.
Leave contact, privacy and push routing
disabled for Raft so reads cross the Msg projection barrier.

The probe checks discovery only. Set `PRIVCHAT_GATE_CATALOG_RPC=1` on Gate to
open a separate mTLS business connection. After Msg returns a traced session binding, Gate
can confirm the full offer for strict v1 clients or the published subset
for selective v2 clients. With the Rust SDK feature `rpc-route-v2`, one
connection can read privacy settings through Logic and send ordinary RPCs
through Msg. The default SDK sends no offer. Reconnect before reauthorizing.
See [negotiation and verification](docs/GATE_SERVICE_ROUTING.md#selective-sdk-routing).

To exercise authenticated privacy and push preference reads, public RTC field checks, configuration reload,
invalid configuration rejection and full-offer fallback after building the split binaries, native probe and SDK
fixtures, run `PRIVCHAT_TEST_GATE_CATALOG=1 bash scripts/gate-msg-e2e.sh split`.
Unset the catalog switches and restart Gate and Logic to disable the pilot.
The separate `remote_moderation_checks_claim_role_and_lease` integration test
checks the Logic listener against a disposable PostgreSQL database.

## ✨ Features

### Core

- 🚀 **High performance**: Measure throughput and tail latency with the [capacity scenarios](reports/gate-msg-capacity.md)
- 🌐 **Multi-protocol**: TCP, WebSocket, QUIC
- 🔧 **Flexible config**: CLI args, config file, env vars
- 📊 **Monitoring**: Prometheus metrics and health checks
- 🛡️ **Security**: JWT auth, rate limiting, CORS
- 🔄 **Graceful shutdown**: Signal handling and clean teardown

### Business Features

- 💬 **Messaging**: Text, image, audio, video, file, location, and more
- 👥 **Friends**: Request, accept, list, remove, blacklist
- 👨‍👩‍👧‍👦 **Groups**: Create, members, roles, mute, approval, QR join
- 📱 **Multi-device sync**: Telegram-style pts sync, multi-device presence
- 📨 **Offline messages**: Event-driven push, sync on connect
- ✅ **Read receipts**: Per-chat and per-group read state, lists, stats
- 📋 **Conversations**: List, pin, hide, mute; unified Channel model; auto-creation
- 🔄 **Message revoke**: Within 2 minutes (sender, owner, admin); replaces editing
- 🔍 **Search**: User search, message history, QR search
- 🔒 **Privacy**: Privacy settings, non-friend message control, source verification
- 📁 **Files**: Upload, download, token management, URL validation; **multi-backend** (local + S3/OSS/COS/MinIO/Garage via OpenDAL)
- 🎨 **Stickers**: Sticker messages (storage TBD)
- 📊 **Deduplication**: Server and client dedup for idempotency

## 🚀 Quick Start

### 1. Tools and source checkout

Install Git, Rust (stable via [rustup](https://rustup.rs/)), a C/C++ toolchain,
`curl`, PostgreSQL 16 with `psql` and `createdb`, and Redis 7. The example provisioning scripts use the `openssl` CLI for keys and certificates; the server binary uses rustls, not OpenSSL.
For protocol code generation, use `flatc` **25.12.19** on `PATH`
(`flatc --version`). If you need to build it, use CMake and the
[v25.12.19-2026-02-06-03fffb2 FlatBuffers release](https://github.com/google/flatbuffers/releases/tag/v25.12.19-2026-02-06-03fffb2):

```bash
git clone --depth 1 --branch v25.12.19-2026-02-06-03fffb2 https://github.com/google/flatbuffers.git
cmake -S flatbuffers -B flatbuffers/build -DFLATBUFFERS_BUILD_TESTS=OFF
cmake --build flatbuffers/build --target flatc --parallel 2
export PATH="$PWD/flatbuffers/build:$PATH"
```

From an empty source directory, check out three sibling repositories. The
dependency commits below are compatible with the split Gate and Msg workspace; do not substitute
the latest branch heads.

```bash
git clone --depth 1 https://github.com/privchat/privchat.git
git init -q msgtrans
git -C msgtrans fetch --depth 1 https://github.com/zoujiaqing/msgtrans.git f13eefef24dd8403e416d271365e01afd70f6b82
git -C msgtrans checkout --detach FETCH_HEAD
git init -q privchat-protocol
git -C privchat-protocol fetch --depth 1 https://github.com/privchat/privchat-protocol.git 6dd4c12c96daeedd5428a4470fbfa4ec041c72f2
git -C privchat-protocol checkout --detach FETCH_HEAD
cd privchat
```

### 2. Prepare the compile schema and build

Start local PostgreSQL and Redis first. Set `PG_BASE` to your local PostgreSQL
URI **without a database name**; use a role that can create databases. Use two
fresh databases: SQLx checks queries against `privchat_build` during compilation,
while `privchat` stays empty until the binary runs its migrations.

```bash
PG_BASE=${PG_BASE:-postgresql://127.0.0.1:5432}
createdb --maintenance-db="$PG_BASE/postgres" privchat_build
createdb --maintenance-db="$PG_BASE/postgres" privchat
BUILD_DATABASE_URL="$PG_BASE/privchat_build"
(
  set -e
  for migration in crates/privchat-logic/migrations/*.sql; do
    case "$migration" in crates/privchat-logic/migrations/000_*) continue ;; esac
    psql "$BUILD_DATABASE_URL" -X -v ON_ERROR_STOP=1 -f "$migration"
  done
  DATABASE_URL="$BUILD_DATABASE_URL" cargo build --bin privchat
)
```

The SQL loop is only for the disposable build database. For an optimized
binary, add `--release` to the same Cargo command and use `target/release/privchat`
instead of `target/debug/privchat` below.

Logic owns the SQL files in `crates/privchat-logic/migrations/`. The root `migrations` symlink keeps older scripts working on systems that support symlinks.

> **Migrations are embedded into the binary at build time.** `crates/privchat-logic/build.rs`
> scans `crates/privchat-logic/migrations/*.sql` (skipping `000_`-prefixed reset scripts), sorts
> them by filename, and bakes them into a `MIGRATIONS` constant. Adding a
> new migration therefore requires a rebuild before `privchat migrate` can
> apply it — there is no runtime SQL-directory read.

### 3. Configure local services

Create a local `.env` with fresh secrets (git ignores it; see
[`SECRETS.md`](SECRETS.md) for the full key list and rotation rules):

```bash
umask 077
cat > .env <<EOF
DATABASE_URL=$PG_BASE/privchat
REDIS_URL=${LOCAL_REDIS_URL:-redis://127.0.0.1:6379}
PRIVCHAT_JWT_SECRET=$(openssl rand -hex 32)
SERVICE_MASTER_KEY=$(openssl rand -hex 32)
PRIVCHAT_METRICS_TOKEN=$(openssl rand -hex 32)
EOF
./target/debug/privchat generate-config quickstart.toml
awk '{gsub(/0\.0\.0\.0/, "127.0.0.1"); print}
     /^\[admin\]$/ {print "host = \"127.0.0.1\""}' quickstart.toml > config.toml
```

This is for a fresh development checkout. The example binds to loopback and
uses the default ports (9001, 9080, 9880, 9090); leave them free or edit
`config.toml` and update the smoke check below.

Hard-required (startup aborts if any is empty — see `Config::validate`):
`DATABASE_URL`, `SERVICE_MASTER_KEY`, `REDIS_URL`. JWT signing config is also
needed for auth — `PRIVCHAT_JWT_SECRET` for HS256, or
`PRIVCHAT_JWT_PRIVATE_KEY_PATH` / `PRIVCHAT_JWT_PUBLIC_KEY_PATH` for RS256
(production uses RS256 + JWKS).

### 4. Initialize the runtime database

Schema changes run through the binary's own `migrate` subcommand — **not**
sqlx-cli. It connects with `DATABASE_URL`, creates a `privchat_migrations`
tracking table, and applies every embedded migration not yet recorded:

```bash
./target/debug/privchat --config-file config.toml migrate
```

This is the **only** supported path for schema changes; never apply SQL by
hand in production.

For 1.0.0-beta the pre-release migration history is consolidated into
`001_baseline.sql` (structure) and `002_data.sql` (initial data and sequence
state). This is a **fresh-database baseline**, not an in-place upgrade from a
pre-beta database. Back up anything needed, recreate the test database, rebuild
the binary, then run `privchat migrate`. Never clear just the ledger or bypass
a checksum mismatch. `crates/privchat-logic/migrations/baseline.json` records the replaced files.
After this release, keep both files immutable and add migrations from `003`.
Both helper shell scripts delegate to the same binary migration runner.

**Optional – full reset (dev only)**:

```bash
set -a && source .env && set +a                              # load DATABASE_URL for psql
psql "$DATABASE_URL" -f crates/privchat-logic/migrations/000_drop_all_tables.sql   # 000_ is skipped by migrate; dev reset only
psql "$DATABASE_URL" -c "DROP TABLE IF EXISTS privchat_migrations;"
./target/debug/privchat --config-file config.toml migrate
```

### 5. Start and smoke-check the server

```bash
./target/debug/privchat --config-file config.toml
```

In another terminal, from the same checkout, verify PostgreSQL readiness and
the metrics listener:

```bash
(set -a; . ./.env; set +a
 curl --fail --silent --show-error -H "X-Service-Key: $SERVICE_MASTER_KEY" \
   http://127.0.0.1:9090/api/service/system/ready
 curl --fail --silent --show-error -H "Authorization: Bearer $PRIVCHAT_METRICS_TOKEN" http://127.0.0.1:9090/metrics)
```

Graceful shutdown: `SIGINT` (Ctrl-C) or `SIGTERM` stops accepting new
connections, flushes pending presence writes, then exits cleanly (P1-11).

## 📋 CLI

### Basic

```bash
privchat --help
privchat --version
privchat --config-file config.toml
```

### Common

```bash
privchat --config-file config.toml
privchat --dev
privchat --quiet
```

> 💡 Prefer config file or env for ports, DB, logs. See [Configuration](#-configuration) and [Environment variables](#-environment-variables).

### Utilities

```bash
privchat generate-config config.toml
privchat validate-config config.toml
privchat show-config
```

## 📝 Configuration

### Create config

```bash
privchat generate-config config.toml
# or
cp config.example.toml config.toml
```

### Format

TOML, nested. **Recommendation**: non-sensitive in config, secrets in env.

**Config split**: Gateway uses `[gateway]` with a **listeners array** (`[[gateway.listeners]]`). File storage and HTTP file service use `[file]` (including `server_port`, `server_api_base_url`). Split processes use the [Gate and Msg settings](docs/GATE_MSG.md).

**Default port spec (PrivChat)**:

| Port | Protocol | Purpose |
|------|----------|---------|
| **9001** | TCP/UDP | Gateway (msgtrans/QUIC); same port for TCP and QUIC |
| **9080** | TCP | WebSocket Gateway (dev); prod may use 9443/wss |
| **9880** | TCP | File HTTP (upload/download) |
| **9090** | TCP | Service API (admin.port), private access only |

Design: **900x** = core gateway, **908x** = HTTP/web, **909x** = admin; avoid 8080-style web semantics.

#### Example

**config.toml**:

```toml
# Gateway: listeners array (production-style)
[gateway]
max_connections = 100000
connection_timeout = 300
heartbeat_interval = 60
use_internal_auth = true

# TCP/QUIC same port 9001
[[gateway.listeners]]
protocol = "tcp"
host = "0.0.0.0"
port = 9001

[[gateway.listeners]]
protocol = "quic"
host = "0.0.0.0"
port = 9001

[[gateway.listeners]]
protocol = "websocket"
host = "0.0.0.0"
port = 9080
path = "/gate"
compression = true

# File: storage + HTTP file service (upload/download)
[file]
server_port = 9880
server_api_base_url = "http://localhost:9880/api/app"
default_storage_source_id = 0
# [[file.storage_sources]] ...

[cache]
l1_max_memory_mb = 256
l1_ttl_secs = 3600

# Redis: use env REDIS_URL
# [cache.redis]
# url = "from REDIS_URL"
# pool_size = 10

# At least one [[file.storage_sources]]; supports local and s3 (S3/OSS/COS/MinIO/Garage)
[[file.storage_sources]]
id = 0
storage_type = "local"
storage_root = "./storage/files"
base_url = "http://localhost:9880/files"

[logging]
level = "info"
format = "compact"
```

**.env** (sensitive):

```bash
DATABASE_URL=postgresql://user:password@localhost/privchat
REDIS_URL=redis://127.0.0.1:6379
PRIVCHAT_JWT_SECRET=your-super-secret-key-minimum-64-chars
```

#### Priority

1. Config file: non-sensitive (ports, paths, log level)
2. Env vars: secrets; override config
3. Precedence: env > config > defaults
4. `.env` is loaded automatically when present

> 💡 Commit config (no secrets); add `.env` to `.gitignore`. Run `privchat generate-config config.toml` for full example. Real config also includes `[system_message]`, `[security]`, etc.; see `config.example.toml`.

### Config precedence

1. **CLI** (highest)
2. **Env** (prefix `PRIVCHAT_`)
3. **Config file**
4. **Defaults** (lowest)

## 🌍 Environment Variables

All options can be set via env with `PRIVCHAT_` prefix. **`.env` is auto-loaded** when present.

### .env example

```bash
DATABASE_URL=postgresql://user:password@localhost/privchat
REDIS_URL=redis://localhost:6379
PRIVCHAT_JWT_SECRET=your-super-secret-key-minimum-64-chars
PRIVCHAT_HOST=0.0.0.0
PRIVCHAT_LOG_LEVEL=info
PRIVCHAT_LOG_FORMAT=json
```

> ⚠️ Add `.env` to `.gitignore`.

### Manual export

```bash
export PRIVCHAT_HOST=0.0.0.0
export DATABASE_URL="postgresql://user:pass@localhost/privchat"
export REDIS_URL="redis://localhost:6379"
export PRIVCHAT_JWT_SECRET="your-super-secret-key-minimum-64-chars"
```

> 💡 Env overrides config; use `.env` or container env in production.

## 🔧 Dev mode

```bash
privchat --dev
```

- Log level: `debug`
- Format: `pretty`
- Verbose output

## 📊 Monitoring

- **Health**: use `GET /api/service/system/health` for liveness and `GET /api/service/system/ready` for PostgreSQL and the configured Logic writer. Both require `X-Service-Key` on the management port.
- **Prometheus**: GET `/metrics` on the private management port (default **9090**), exposing:
  - `privchat_connections_current`, `privchat_rpc_total{route}`, `privchat_rpc_duration_seconds{route}`, `privchat_messages_sent_total`.
- Scrape example: `curl -H "Authorization: Bearer $PRIVCHAT_METRICS_TOKEN" http://localhost:9090/metrics`; configure Prometheus and Grafana as needed.
- Set a dedicated `PRIVCHAT_METRICS_TOKEN` before startup (e.g. `openssl rand -hex 32`). Scraping is disabled if the token is missing, invalid or equal to the admin key. Keep management private and encrypt remote scrapes.

### Admin API

Use the private service listener (`admin.port`, default **9090**) with `X-Service-Key`:

- `POST/GET /api/service/users`, `/api/service/users/{user_id}` – user management
- `GET/DELETE /api/service/groups`, `/api/service/groups/{group_id}` – group management
- `POST/GET /api/service/friendships`, `/api/service/friendships`, `/api/service/friendships/user/{user_id}` – friendships
- `GET /api/service/login-logs`, `/api/service/devices`, `/api/service/stats/*`, `/api/service/messages`, etc.

See `scripts/README.md` and `scripts/test_admin_api.py`.

## 🛡️ Security (production)

- Use config file for most settings; env for secrets.
- Set `PRIVCHAT_JWT_SECRET` with e.g. `openssl rand -hex 32`.
- Keep `.env` out of version control.

## 🐳 Docker

### Dockerfile

This standalone runtime image uses a release binary built with the quick start on a compatible Linux architecture and distribution. Mount configuration and certificates at runtime and run migrations separately. For split deployments, package Gate and Msg separately and keep internal ports private.

```dockerfile
FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y ca-certificates
COPY target/release/privchat /usr/local/bin/privchat
EXPOSE 9001/tcp 9001/udp 9080/tcp 9880/tcp
CMD ["privchat", "--config-file", "/etc/privchat/config.toml"]
```

### Docker Compose

```yaml
version: '3.8'
services:
  privchat:
    build: .
    volumes:
      - ./config.toml:/etc/privchat/config.toml:ro
      - ./certs:/certs:ro
    ports:
      - "9001:9001/tcp"
      - "9001:9001/udp"   # QUIC
      - "9080:9080"   # WebSocket Gateway
      - "9880:9880"   # HTTP file service (upload/download)
    environment:
      - DATABASE_URL=postgresql://user:pass@postgres/privchat
      - REDIS_URL=redis://redis:6379
      - PRIVCHAT_JWT_SECRET=${PRIVCHAT_JWT_SECRET}
    depends_on:
      - postgres
      - redis

  postgres:
    image: postgres:17
    environment:
      - POSTGRES_DB=privchat
      - POSTGRES_USER=user
      - POSTGRES_PASSWORD=pass

  redis:
    image: redis:7-alpine
```

## 📈 Performance

- Increase `fs.file-max` and `net.core.somaxconn` as needed.
- Tune `--max-connections`, `--worker-threads`, `--tcp-port 9001`, `--ws-port 9080`, `--enable-metrics`.

## 🚨 Troubleshooting

- **Port in use**: `lsof -i :9001` (or `:9080`); use `--tcp-port` / `--ws-port` to change.
- **Config errors**: `privchat validate-config config.toml` and `privchat show-config`.
- **Debug**: `privchat --log-level trace --log-format pretty` or `--dev -vv`.

## 🏗️ Modules

Modular layout:

```
privchat/
├── 🔐 auth         - JWT, device management, token revocation
├── 💬 message      - send, receive, route, store
├── 👥 contact      - friends, requests, blacklist
├── 👨‍👩‍👧‍👦 group        - groups, members, permissions
├── 🔍 search       - user/message search, privacy
├── 💾 storage      - PostgreSQL, repositories
├── 📦 cache        - L1 memory, L2 Redis
├── 📁 file         - upload, tokens, URL validation; multi-backend (local + S3/OSS/COS/MinIO, OpenDAL)
├── 🔔 notification - system notifications, push
├── 👁️ presence     - online/typing, subscriptions
├── 🔒 privacy      - settings, source verification
├── 🛡️ security     - rate limit, IP blacklist
├── 📊 monitoring   - Prometheus, health
└── 🚀 transport   - TCP/WebSocket/QUIC
```

### Stack

| Layer    | Tech              | Notes                    |
|----------|-------------------|--------------------------|
| Transport| msgtrans          | TCP/WS/QUIC              |
| App      | Tokio + Async Rust| Concurrency              |
| Storage  | PostgreSQL + sqlx | Consistency              |
| Cache    | Redis + memory    | Two-level                |
| Queue    | Redis Pub/Sub     | Events                   |
| Monitoring | Prometheus + Tracing | Metrics, tracing   |

## 📋 Feature List

### SDK vs server alignment

**Current alignment: high, but not a blanket 100%.**

The core SDK-facing IM surface is implemented, while a few endpoints are still
partial or intentionally delegated to client/local storage. The table below is
kept conservative and reflects the current server code rather than the older
"26/26 phases" status.

| Category      | SDK | Server RPC | Status | Notes |
|---------------|-----|------------|--------|-------|
| Account       | ✅  | ✅         | Stable | register, login, refresh, unified token API, device sessions |
| Send message  | ✅  | ✅         | Stable | send, attachments, echo, dedup, persistence |
| Message query | ✅  | ✅         | Stable | history, read state, entity sync, full-text search (`message/history/search`) |
| Message ops   | ✅  | ✅         | Stable | revoke, add/remove/list/stats reactions |
| Conversations | ✅  | ✅         | Stable | entity/sync_entities + local get_channels; pin, hide, mute, direct/get_or_create |
| Friends       | ✅  | ✅         | Stable | apply, accept, reject, recall, remove, alias, tombstone sync |
| Groups        | ✅  | ✅         | Stable | create, members, roles, settings, QR join, approval |
| Presence      | ✅  | ✅         | Stable | current status and realtime `presence_changed` delivery |
| Typing        | ✅  | ✅         | Stable | send typing with server-side rate limit |
| File up/down  | ✅  | ✅         | Mostly done | upload token, HTTP upload/download, resumable chunked upload, digest-based dedup, local + S3-compatible backends; quota/callback enrichment pending |
| Sync          | ✅  | ✅         | Stable | pts, idempotency, gap detection, Commit Log, cache, fan-out, shared send-permission check |
| Devices       | ✅  | ✅         | Stable | list, revoke, revoke_all, update_name, kick |
| Search        | ✅  | ✅         | Stable | user, QR, and full-text message search |
| Privacy       | ✅  | ✅         | Stable | get/update privacy settings and source validation |
| Blacklist     | ✅  | ✅         | Stable | add, remove, list, check |
| QR login      | ✅  | ✅         | Stable | unauth scene creation, scan/confirm/reject state machine, push pipeline |
| Bot follow    | ✅  | ✅         | Stable | account/bot/follow and unfollow, relation persistence, server-event emit |
| Channel transfer | ✅ | ✅      | Stable | wire-layer transfer relay via server-event dispatch |
| Push          | ✅  | ✅         | Mostly done | planner/worker with APNs, FCM, HMS, Xiaomi, Oppo, Vivo, Lenovo, ZTE, Meizu (9 providers under `src/push/provider/`) |

**Sync**:
- Active routes: `sync/submit`, `sync/get_difference`, `sync/get_channel_pts`,
  `sync/batch_get_channel_pts`, `sync/session_ready`
- Implemented: pts allocation, idempotency, gap detection, Commit Log, cache,
  fan-out, batch query
- Remaining hardening: channel permission validation, online-user cache cleanup,
  and integration-test refresh

**Recent server-side additions after the old README snapshot**:
- Unified service token API: `/api/service/auth/{issue,refresh,introspect,revoke}` + JWKS
- Web/PC QR login: unauth RPC `qr_login/create_scene` and HTTP scan/confirm/reject flow
- Permanent user/group QR keys and QR URL builder
- Bot follow/unfollow and generic server-event dispatch
- Room subscribe tickets and channel transfer send endpoint
- Multi-vendor offline push provider pipeline
- Prometheus `/metrics` endpoint with core connection/RPC/delivery counters

**Channel model**:
- Removed `channel/create` and `channel/join`; channels auto-created from friend/group actions
- `channel/delete` → `channel/hide` (local hide)
- Added `channel/mute` (notification preference)
- Unified Channel model (list + channel info)

### ✅ Implemented

#### Auth & connection
- JWT, refresh tokens, device management, token revocation, unified service token API
- Login: `AuthorizationRequest`/`AuthorizationResponse`; HTTP service token endpoints
- Multi-device: SessionManager
- Heartbeat: PingRequest/PongResponse; unauth connecting-session watchdog
- Devices: `device/list`, `device/revoke`, `device/update`

#### Messaging
- Send/Recv, MessageRouter, offline push, storage (PostgreSQL), history (`message/history/get`), revoke (`message/revoke`, 2 min), @mentions, reply, Reactions (add/remove/list/stats), echo, dedup

#### Friends
- Apply, accept, list, remove, pending; blacklist add/remove/list/check; block non-friend messages; optional non-friend messaging

#### Groups
- Create, info, list; member add/remove/list/leave; roles (Owner/Admin/Member), transfer_owner, set admin, permissions, mute/unmute, mute_all, settings get/update, QR generate/join, approval list/handle

#### Message status
- `message/status/read_pts`, `count`, `read_list`, `read_stats`

#### Presence
- subscribe, query, batch_query, unsubscribe, stats

#### Typing
- `typing/send`, receive, stats

#### Notifications and push
- Friend request, group invite, kick, revoke, system (5 types)
- Push planner/worker with Redis online check and multi-vendor providers

#### Search & privacy
- `account/search/query`, `by-qrcode`, `account/user/detail`, share_card; `account/privacy/get`, `update`; source verification

#### Refresh token storage

Split Msg delegates refresh metadata to Logic over the authenticated internal
connection. Grant the standalone channel writer or regional planner the
following privileges before startup. Only the regional planner needs the
second grant for rollback-only planning. Replace the role names as deployed.

```sql
GRANT SELECT, INSERT (jti, user_id, device_id, token_hash, session_version, expires_at, created_at),
      UPDATE (last_used_at, revoked_at, revoke_reason)
      ON privchat_refresh_tokens TO channel_writer, regional_planner;
GRANT SELECT, INSERT (user_id, operation_id), UPDATE (operation_id)
      ON privchat_refresh_heads TO regional_planner;
```

#### Group profile permissions

For standalone updates (106), extend the existing message writer grants
with the two profile columns. Configure `PRIVCHAT_ADMIN_READ_DATABASE_URL`
for post-commit member notifications. Regional planning (105) uses the
planner connection for profile and timeline writes inside a transaction
that always rolls back. It must support the same writes as rename replay.

```sql
GRANT UPDATE (name, description) ON privchat_groups TO message_writer;
```

#### Group QR and approval permissions

Logic handles group QR lookups (101), standalone rotation and admission
(102), approval reads (5) and standalone decisions (107). The serving Msg
scans expired applications in bounded batches. Add these grants to the existing standalone roles before startup.
Regional writes continue through Raft membership commands.

```sql
GRANT SELECT (qr_key) ON privchat_groups TO channel_writer;
GRANT UPDATE (qr_key) ON privchat_groups TO message_writer;
GRANT SELECT, INSERT (request_id, group_id, user_id, method_type, method_ref,
                      status, message, created_at, updated_at, expires_at),
      UPDATE (status, updated_at, handler_id, reject_reason)
      ON privchat_group_join_requests TO message_writer;
```

#### User QR permissions

Logic serves personal card lookups (103) and fenced standalone rotations
(104). Regional planning uses 103 with the existing account version sequence.
Grant these additional privileges to the corresponding roles.

```sql
GRANT SELECT (qr_key) ON privchat_users TO channel_writer, regional_planner;
GRANT SELECT (qr_key), UPDATE (qr_key) ON privchat_users TO message_writer;
GRANT USAGE ON SEQUENCE privchat_user_entity_sync_version_seq TO message_writer;
```

#### File upload/download

Logic owns attachment placement, claim replay and metadata transactions.
Embedded uploads publish verified bytes through a callback before Logic commits.
If publication fails, Logic rolls back the placement. If the process dies after
publication, a retry checks the existing object's digest and size before reuse.
Independent File workers use private staging and authenticated completion
requests. They do not require PostgreSQL credentials. Both paths return the
stored ciphertext metadata when concurrent uploads converge on one object.

After File validates the transport and upload limits, both preparation RPCs
use the same Logic code to choose a credential or reserve a file ID. A digest
hit returns a claim credential without creating ownership. A forced chunked
upload skips that lookup. On a miss, independent File supplies the endpoint
for its own reservation. Embedded whole uploads use a reusable credential.
`file/validate_token` never consumes the credential. Store failures return an
RPC error so clients can distinguish them from an invalid token.

For `file/upload_callback`, Logic checks the authenticated uploader and the
exact file ID. Existing-file claims reuse the row returned for that credential
without reading the upload volume. For embedded whole uploads, File reads
the completion record without creating directories or locks. A missing or
corrupt record requires fresh preparation. A transient I/O failure can be
retried. Chunked callbacks use the published credential digest in Logic, so
verification still works after File removes the temporary session.

With independent completion, each File worker sweeps its own proxy sessions
under its current lease. Msg skips the proxy staging scan. Embedded File
retains the local S3 multipart recovery loop when direct upload is enabled.
An unreadable manifest without a recovery anchor requires operator review.
A missing anchor alone cannot prove the upload was never issued.

- `file/request_upload_token`, `upload_callback`, `validate_token`; HTTP file server (port **9880**); **multi-backend** (local FS + S3/OSS/COS/MinIO/Garage via OpenDAL, `default_storage_source_id`); token and URL validation

#### Devices
- list, revoke, revoke_all, update_name, kick_device, kick_other_devices

#### pts sync
- Timeline commits assign PTS per channel. Logic reads authorized history from PostgreSQL and merges the applied Raft suffix when needed. Redis remains in use for offline delivery and unread caching.
- Sync RPCs include `sync/get_channel_pts`, `sync/get_difference`, `sync/submit` and `sync/batch_get_channel_pts`.

#### QR, service API, and server integration
- QR login scene lifecycle and unauth push pipeline
- User/group QR key persistence and URL builder
- Bot follow/unfollow with server-event notification
- Channel Transfer wire-layer utilities and `/api/service/transfer/send`
- Room subscribe ticket issuer
- Generic server-event envelope for downstream application modules

### ⚠️ Partial

#### Message types
- Basic: Text, Image, Audio, Video, File, Location, System; design done (forward, batch forward, placeholders)
- Payload: currently string; need content + metadata
- Advanced types (cards, stickers, red packets, transfer, H5 share): not implemented

#### File storage
- Token management, URL validation ✅
- **Attachment encryption (v1)** ✅ — per-file content key, sealed objects, and
  `file/get_url` releasing the key only to authorized channel members
  (`ATTACHMENT_ENCRYPTION_SPEC`). Legacy plaintext objects stay readable
  (`encryption_version=0`, no key returned).
- **Multi-backend**: local FS + S3/OSS/COS/MinIO/Garage (OpenDAL, `[[file.storage_sources]]`) ✅
- **Resumable chunked upload** ✅ — `/api/app/files/chunk`, manifest with per-part
  digests, geometry-based part accounting, S3 multipart passthrough. Dedup ("instant
  upload") is claimed by content digest, so a re-send of a known file transfers no bytes.
- Stickers: RPC done, storage TBD
- **Image compression & thumbnails**: SDK (default thumbnail, video hook Thumbnail/Compress, auto-download thumb on receive) ✅
- Upload callback, quotas, media post-processing and content review hooks still need hardening

#### Persistence
- PostgreSQL, repositories, migrations ✅; all business logic uses DB; memory cache for perf
- Index/query tuning TBD

#### Sync and offline hardening
- `sync/submit` channel permission ✅ — shares `authorize_send_to_channel` with the
  wire send path. It used to carry a hand-copied subset (membership + mute) that
  missed role permissions, `allow_member_post`, blocking, friendship and privacy;
  a blocked user could get through here but not over wire. One implementation now.
- Expired offline message cleanup ✅ — `offline_worker` sweeps every 24h
  (`cleanup_expired_messages`), with `messages_expired` in its stats line
- Some older integration tests and examples still need protocol-shape updates

### ❌ Not implemented (planned)

Scoped to what is genuinely absent — pieces that exist but are unfinished live under
**⚠️ Partial** above, so this list stays usable for planning.

- **Operational validation** (P1). The [regional monitoring guide](docs/REGIONAL_RAFT.md#单区指标采集与告警)
  includes scrape targets, alert rules and a Grafana dashboard. Validate on-call
  delivery in your deployment. Set `expect_traffic="true"` for continuously busy
  clusters to alert on five minutes without online sessions. Distributed tracing
  export remains open.
- **Perf** (P2): batch send, index/query tuning, cache warmup, slow-query analysis
- **Backup / DR** (P2): backup, restore and disaster-recovery runbooks.
  Load testing is *partially* covered — `scripts/pre-loadtest-check.sh` and
  `scripts/ci_gate.sh` exist and gate results are tracked in
  `privchat-docs/spec/06-ops/RELEASE_GATE.md`; the socket-stall harness is
  implemented (`privchat-load` `SocketStallProxy`, true TCP zero-window) and
  first ran on 2026-11-12. Commit `2565f83` shortened the lock window in
  `sync/submit`. The best co-located results still missed G7 targets for
  sender P99 and throughput. Isolated-host G7 verification remains open.
  The regional Raft soak measures a separate workload.

**Not on this list by design**: connection quality / reconnect / backoff / weak-network
handling. Those live in the client SDK (`privchat-sdk`), not here — the server side is
heartbeat + session lifecycle, which is implemented.

## 📊 Project status

### Completion

- **Server feature coverage**: high, roughly mid/high-90s for core IM features; not a verified 99%
- **SDK**: 95% ✅ (core + media preprocessing/thumbnails)
- **Production readiness**: in progress (monitoring basics done; load test, alerting, DR and backup still pending)
- **Tests**: run `cargo test --lib` for the unit suite. DB-backed integration tests
  (`tests/*_db_test.rs`, `tests/device_session_reactivate_test.rs`) need
  `PRIVCHAT_TEST_DATABASE_URL` or `DATABASE_URL` and **fail rather than skip** without
  it — a skipped test recorded as "passed" proves nothing about a SQL contract.
  Full `cargo test --no-fail-fast` still needs test/example updates after the protocol
  and transfer refactors. (No pass/fail counts here on purpose: they go stale within
  days and then quietly misinform.)
- **SDK–server alignment**: high for core workflows, with advanced search/media/sticker/storage gaps still tracked

### Module completion (summary)

| Module        | Status | Notes |
|---------------|--------|-------|
| Core messaging| Stable | Send, receive, revoke, mention, reply, reaction, dedup |
| Message types | Mostly done | Common types supported; richer payload parsing and advanced types pending |
| Offline       | Mostly done | Queue, push path and 24h expiry sweep done; load verification pending |
| Auth          | Stable | JWT, refresh token repository, devices, unified service token API |
| Conversations | Stable | entity sync, direct get/create, pin, hide, mute |
| Read receipts | Stable | `read_pts`, count, list, stats |
| Groups        | Stable | Members, roles, settings, QR join, approval |
| File storage  | Mostly done | Local + S3-compatible OpenDAL, resumable chunked upload; quota/callback hooks pending |
| Friends       | Stable | Request lifecycle, alias, blacklist, tombstone sync |
| Presence      | Stable | User aggregation and realtime delivery |
| Push          | Mostly done | Planner/worker + multi-vendor providers; operational validation pending |
| QR login      | Stable | Scene state machine and unauth push pipeline |
| Bot follow    | Stable | Follow relation and server-event emit |
| Channel transfer | Stable | Wire validation and server-event dispatch path |
| Stickers      | Partial | Package/list RPC exists; durable storage still TBD |
| Search        | Stable | User/QR search + full-text message search |
| pts sync      | Mostly done | Core path + permission validation done; integration test refresh pending |
| Persistence   | Mostly done | PostgreSQL + repositories + migrations; index/query tuning pending |

### Production checklist

**Ready or mostly ready**: persistence, dedup, auth/session/device management, structured logging, `/metrics`, core IM workflows, QR login, transfer, Push pipeline.

**Still required before production sign-off**: full integration test refresh, long-run
load/soak, deployed dashboard and alert delivery checks, distributed tracing export, backup/restore,
DR plan.

**Learned the hard way (2026-08-24)**: every health signal can be green while the
service is unusable — `systemd active`, port listening, HTTP login all fine, yet zero
sessions could connect for 13.4 hours. Liveness checks that only prove the process
exists are not enough; watch `在线会话` and alert on a sustained zero. Root cause was
upstream (an edge nginx forwarding the bare-TCP gateway through `http {}` instead of
`stream {}`, corrupting the first packet) — see
`privchat-docs/spec/06-ops/DEPLOYMENT_SPEC.md` §12.1.1.

**By design**: message editing is not implemented. Use revoke-and-resend.

## 🚀 Roadmap

> Items are removed from here once shipped — a roadmap that still lists finished work
> stops being usable for planning. Last reconciled against the source on 2026-08-25.

### Near-term (P0)
1. Refresh failing tests/examples after FlatBuffers and transfer refactors
2. Validate the [Grafana dashboard](deploy/grafana/regional-raft.json) and delivery of
   [regional alerts](deploy/prometheus/regional-raft.rules.yml) during coordinator failover.
3. Long-run load/soak and DB/query/cache/pool tuning
   (harness exists: `scripts/pre-loadtest-check.sh`, `scripts/ci_gate.sh`)
4. Distributed tracing export (OpenTelemetry) — `tracing` is wired, export is not

### Short-term (P1)
5. Message pin, forward improvements
6. **Media**: ✅ Image (SDK thumbnails, optional compress; server S3/OSS); ✅ Video (SDK hook, auto-download thumb; server multi-backend); Voice (STT, progress); File preview (Office, PDF)
7. Group: announcements, polls, files, sub-channels
8. Sticker durable storage (RPC exists, backed by memory today)
9. Upload quotas and callback enrichment

### Mid-term (P2)
10. Validate calls on physical devices and evaluate screen sharing and recording
11. **Message** E2EE (Signal, X3DH, Double Ratchet, safety number, secret chat,
    disappearing). Note that **attachment encryption is already shipped** — per-file
    content key, sealed objects, `file/get_url` hands the key only to authorized
    members (see `ATTACHMENT_ENCRYPTION_SPEC`). What remains is the message body.
12. Bots: webhooks, /commands, auto-reply, scheduled, templates
    (follow/unfollow and the service protocol are done)
13. Enterprise: org, permissions, audit, SSO, export, admin UI

### Long-term (P3)
14. Cross-region Msg replication, routing, regional failover and CDN
15. AI: translation, moderation, recommendations, assistant, STT, OCR
16. Compression, connection pool, multi-level cache, load balancing, scaling

## 📊 Progress

*(This section used to carry a date and a "recent work" list that nobody updated. What
belongs here is the shape of the gap, not a changelog — git already has that.)*

- **RPC surface**: See [route registration](src/rpc/mod.rs).
  Account, message, group, friend, channel, sync, file, device, presence, QR, sticker,
  blacklist, bot.
- **Core feature coverage**: high. Core IM workflows, multi-device, persistence, sync,
  file storage (incl. resumable chunked upload and attachment encryption), QR login,
  bot follow, channel transfer, Push and service APIs are all present.
- **Production readiness**: the gap is *operational*, not functional — alerting,
  dashboards, tracing export, long-run soak, backup/DR. See Roadmap P0.

## 📚 Docs

Design docs live under **privchat-docs** or **privchat/docs**; see repo layout.

- [OFFLINE_SPEC.md](../privchat-docs/spec/02-server/OFFLINE_SPEC.md)
- [SEARCH_SPEC.md](../privchat-docs/spec/05-feature/SEARCH_SPEC.md)
- [DEPLOYMENT_SPEC.md](../privchat-docs/spec/06-ops/DEPLOYMENT_SPEC.md)
- Legacy design notes are archived under `../privchat-docs/_archive/legacy/` and `../privchat-docs/_archive/design-iterations/`.
- Auth, blacklist, message revoke, read receipt, persistence, RPC, file storage – under `privchat-docs` or `docs/`

## 📄 License

Apache-2.0. See [LICENSE](LICENSE).

## 🤝 Contributing

Contribution guide is not yet checked into this package. Please open an issue or follow the repository conventions for now.

## 📞 Support

- [GitHub Issues](https://github.com/privchat/privchat/issues)
- [zoujiaqing@gmail.com](mailto:zoujiaqing@gmail.com)

---

## 🌟 Credits

- [Tokio](https://tokio.rs/) – async runtime
- [MsgTrans](https://github.com/zoujiaqing/msgtrans) – transport
- [sqlx](https://github.com/launchbadge/sqlx) – database
- [tracing](https://github.com/tokio-rs/tracing) – logging
- [serde](https://serde.rs/) – serialization

---

<div align="center">

**PrivChat Server** – Faster, more stable, more secure chat 🚀

[![Build Status](https://img.shields.io/badge/build-passing-brightgreen)]()
[![Test Coverage](https://img.shields.io/badge/coverage-95%25-brightgreen)]()
[![License](https://img.shields.io/badge/license-Apache--2.0-blue)](LICENSE)
[![Rust Version](https://img.shields.io/badge/rust-1.90%2B-orange)]()

**Core**: high coverage | **Production**: in progress | **Tests**: lib tests pass, full suite needs refresh | **SDK alignment**: high


*Status: core library tests pass; integration tests/examples need refresh after protocol and transfer refactors*
*Done: Messaging, groups, friends, @mention, reply, Reaction, presence, typing, notifications, file up/down, conversations, QR login, bot follow, transfer, Push*
*Recent: unified token API, QR keys, server-event dispatch, room tickets, multi-vendor Push*
*Next: test refresh, sync/offline hardening, observability, load testing*

[Quick Start](#-quick-start) • [Feature List](#-feature-list) • [Docs](../privchat-docs/spec)

</div>
