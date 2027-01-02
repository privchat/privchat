# PrivChat

[官网](https://privchat.dev/zh-hans/) · [部署方式](https://privchat.dev/zh-hans/server/) · [协议与架构](https://privchat.dev/zh-hans/architecture/)

[English](README.md) | [简体中文](README.zh-Hans.md)

基于 Rust 构建的高性能、安全的即时通讯服务器

## 🎯 愿景

PrivChat 致力于打造一个**安全、高性能、功能完整**的现代即时通讯系统，提供类似 Telegram 的用户体验，同时保持架构的简洁性和可维护性。

### 核心目标

- 🔒 **附件静态加密**。服务端向有权限的用户发放文件密钥。消息正文端到端加密仍在规划中。
- ⚡ **单区高可用**。多 Gate 和多 Msg 使用区内 Raft。[本机长稳与故障验收记录](reports/regional-raft.md)列出了负载和限制。
- 🌍 **就近接入**。多地 Gate 可接入同一个 Msg Region。多 Region 写入仍在规划中。
- 🎨 **用户友好**：直观易用、功能丰富、体验流畅
- 🔧 **开发者友好**：清晰架构、完整文档、易于扩展

### 设计理念

1. **Local-First 架构**：客户端优先，离线可用，增量同步
2. **Actor 模型**：隔离并发、保证一致性、简化复杂度
3. **多协议支持**：TCP/WebSocket/QUIC 统一抽象
4. **模块化设计**：清晰分层、职责单一、易于测试
5. **生产就绪**：完整监控、日志追踪、灾难恢复
6. **安全优先**：防范恶意攻击、保护用户资产、学习微信安全设计

### 安全设计原则

#### 🚫 不实现消息编辑功能

**安全考虑**：
- ❌ **Telegram 教训**：消息编辑功能被恶意利用篡改 USDT 地址，导致用户资产被盗
- ❌ **信任问题**：历史消息可被编辑，无法保证消息的真实性和不可篡改性
- ❌ **金融风险**：涉及转账、收款、合同等场景时，编辑功能成为重大安全隐患

**替代方案**（学习微信）：
- ✅ **撤回 + 重发**：用户可撤回消息（2分钟内），本地编辑后重新发送
- ✅ **明确标记**：撤回操作会在聊天记录中留下"XXX 撤回了一条消息"的系统提示
- ✅ **时间限制**：撤回有时间窗口（2分钟），防止长时间后篡改历史
- ✅ **保留证据**：服务端可选保留撤回消息的审计日志（企业版功能）

**设计哲学**：
> 消息的不可篡改性比编辑便利性更重要。宁可让用户撤回重发，也不给恶意用户留下可乘之机。

## 💡 现在就能拿到的东西

*与上面的「愿景」分开写：愿景说的是要去哪里，下面这些是**代码里已经有的**，读源码即可核对。*

| | 为什么值得一提 |
|---|---|
| **默认单进程** | Rust，不用装 JVM 或任何运行时。迁移 SQL 编译进二进制，`privchat migrate` 不可能和构建脱节。 |
| **消息不可编辑** | 这不是没做，是故意不做。Telegram 的编辑功能被用来事后替换 USDT 收款地址；历史不可变直接消灭这一类诈骗。改用「撤回 + 重发」。 |
| **附件静态加密** | 每文件独立内容密钥、密文对象。`file/get_url` 只把密钥交给该频道有权限的成员，且每次释放都按附件绑定的那条消息做鉴权。 |
| **分片续传 + 秒传** | 逐片摘要、按几何量对账。重发服务端已有的文件不传字节，按内容摘要认领。 |
| **Telegram 式 `pts` 增量同步** | 按频道的序列号、缺口检测、commit log。客户端断点续传，而不是重拉历史。 |
| **存储自己选** | 本地 FS，加上任何说 S3 协议的对象存储——AWS S3、阿里云 OSS、腾讯云 COS、MinIO、Garage——经 OpenDAL 接入，按存储源分别配置，不绑定单一厂商。 |
| **开箱 9 家推送厂商** | APNs、FCM、HMS、小米、OPPO、vivo、联想、中兴、魅族——国内 Android 真正需要的那些，FCM 在这里到不了。 |
| **三套一方 SDK** | Rust（核心）、TypeScript、Kotlin Multiplatform，共用同一份协议定义，wire 格式不会各端跑偏。 |
| **RPC 模块** | account、message、group、friend、channel、sync、file、device、presence、QR、sticker、blacklist、bot。 |

## 全球多节点 Gateway Server 与单区域 Raft Message Server

| 部署方式 | 进程 | 适用场景 |
|---|---|---|
| 默认单体 | `privchat` | 本地开发和简单部署。内置接入与消息处理，使用 PostgreSQL 事务 |
| 独立接入层 | 多个 `privchat-gate` + 一个 `privchat-msg` | 按用户所在地增加接入点，独立扩缩连接容量，保持一个消息写入入口 |
| 单区域 Raft 集群（实验性） | 多个 Gate + 3、5 或 7 个 Msg 投票节点 | 在隔离环境验证多数派提交、故障切换、分片迁移与恢复 |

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

**全球接入**。上图是集群部署示例。可在不同城市部署 Gate，通过 DNS、负载均衡或客户端入口列表引导用户连接。部署方负责选路和到 Msg 的网络。每个 Gate 使用独立身份与注册密钥，校验 Msg 证书公钥指纹，通过一条活动双向链路转发请求和设备投递。Gate 不需要数据库凭据，不参与投票，也不分配消息 ID 或频道 PTS。当前所有入口连接同一 Msg 区域。跨区域消息复制、自动跨区切主和全球多活写入仍在规划中。

**提交与恢复**。Msg 负责权限、幂等、排序和投递。Raft 模式中，每票使用独占的原生 WAL。纳入 Raft 的写入由多数派持久提交、Leader 顺序应用后确认，PostgreSQL 可异步追平。失去多数派时停止提交。协调者切换时连接会中断，新协调者完成任期确认、取得数据库单写锁并追平后才接入。SDK 重新认证，沿用原幂等键重试结果未知的写入，并按 PTS 补差。

**部署入口**。先按下方快速开始准备同级源码、编译库和运行库。业务协议用 `flatc` 生成，Raft 直接编译[仓库内的 Rust 类型](vendor/raft-proto/README.md)。设置构建库 `DATABASE_URL` 后选择一种构建方式。默认 `cargo build --release` 只构建单体。单体用 `privchat migrate`，拆分版用 `privchat-logic migrate`。拆分版可构建的范围与独立业务运行进度见 [Phase 3 状态](reports/embedded-roles.md)。

| Build | Release binaries |
| --- | --- |
| `bash scripts/build-server.sh monolith` | `target/monolith/release/privchat` |
| `bash scripts/build-server.sh split` | `target/split/release/` → `privchat-gate`, `privchat-msg`, `privchat-logic`, `privchat-file` |

首次拆分部署时，在受控的空目录中执行 `target/split/release/privchat-msg generate-config config.toml`
生成随机密钥和本地测试证书。升级时保留已有配置和正式证书。使用迁移账户设置
`DATABASE_URL` 后执行 `target/split/release/privchat-logic migrate`，无需单体程序。


升级单体、Msg 或 Logic 前，请先在业务库和独立目录库应用[迁移 018](crates/privchat-logic/migrations/README.md#database-identity-for-logic-pools)。每个数据库使用独立标识，物理备库通过主库复制获取标识。单写模式的应用池和内嵌投影池还会在新连接上核验当前写锁会话。数据库代理需要支持会话级连接。启用独立 Logic 通话后台任务前，先应用[迁移 019](crates/privchat-logic/migrations/README.md#call-effect-leases)。

1. [拆分部署](docs/GATE_MSG.md)使用 [Gate 配置样例](gate.example.toml)。Msg 设置 `PRIVCHAT_MSG_BIND` 和 `PRIVCHAT_GATE_KEYS`，各 Gate 只接收自己的 `PRIVCHAT_GATE_SECRET`。配置多个种子和对应指纹，可选 `discovery_dir` 保存发现地址。验证注册后再切流。
2. [单区域 Raft 手册](docs/REGIONAL_RAFT.md)配合 [Raft 样例](raft.example.toml)说明 `PRIVCHAT_RAFT_CONFIG`、`PRIVCHAT_RAFT_KEYS`、在线换票、快照、归档和恢复。仅全新集群首次初始化使用 `PRIVCHAT_RAFT_BOOTSTRAP=1`。禁止直接在已有生产库试启，绑定后的库不能直接退回普通模式。不要用 Redis multi 模式代替 Raft。
3. PostgreSQL、Redis 和对象存储需分别配置高可用与备份。Raft 日志只覆盖部分业务状态。恢复需保留匹配的数据库一致备份、日志和归档。上线前实测跨站点延迟、断链重连、慢端积压与恢复时间。

**验收依据**：[单体与双 Gate](reports/gate-msg-acceptance.md) · [接入容量](reports/gate-msg-capacity.md) · [Raft 故障记录](reports/regional-raft.md) · [当前原生 WAL 复验](docs/REGIONAL_RAFT.md#本机复验)。本机回环数据不能代表公网容量，旧 SQLite 成绩不能代表当前 WAL。

**相关服务**：[通话控制](docs/CALL_SERVER.md)支持配置单聊 WebRTC 和群聊 LiveKit SFU，[离线来电](docs/CALL_PUSH_DELIVERY.md)另需推送配置和终端验收。消息正文端到端加密、跨区容灾和生产长时压测仍需推进。

## ✨ 特性

### 核心特性
- 🚀 **高性能**: 百万级并发、毫秒级消息延迟是目标，不是当前发布承诺；以版本绑定的压测报告为准
- 🌐 **多协议**: 统一支持 TCP、WebSocket、QUIC 协议
- 🔧 **灵活配置**: 完整的命令行参数、配置文件和环境变量支持
- 📊 **监控完备**: 内置 Prometheus 监控和健康检查
- 🛡️ **安全可靠**: JWT 认证、速率限制、CORS 保护
- 🔄 **优雅关闭**: 支持优雅关闭和信号处理

### 业务功能
- 💬 **消息系统**: 支持文本、图片、音频、视频、文件、位置等多种消息类型
- 👥 **好友系统**: 好友申请、接受、列表、删除、黑名单管理
- 👨‍👩‍👧‍👦 **群组管理**: 创建群组、成员管理、角色权限、禁言、审批、二维码加群
- 📱 **多设备同步**: Telegram 式 pts 同步机制，支持多设备在线状态管理
- 📨 **离线消息**: 事件驱动推送，连接时自动同步离线消息
- ✅ **已读回执**: 私聊和群聊已读状态跟踪，已读列表和统计查询
- 📋 **会话管理**: 会话列表、置顶、隐藏、静音，统一 Channel 模型，自动创建机制
- 🔄 **消息撤回**: 2分钟内可撤回消息（发送者、群主、管理员），安全替代消息编辑功能
- 🔍 **搜索功能**: 用户搜索、消息历史搜索、二维码搜索
- 🔒 **隐私控制**: 隐私设置、非好友消息控制、来源验证
- 📁 **文件管理**: 文件上传、下载、Token 管理、URL 验证；**多存储源**（本地 + S3/OSS/COS/MinIO/Garage，OpenDAL 统一 API）
- 🎨 **表情包**: 表情包消息支持（存储功能待完善）
- 📊 **消息去重**: 服务端和客户端双重去重机制，保证消息幂等性

## 🚀 快速开始

默认启动单体。若需独立运行 `privchat-gate` 和 `privchat-msg`，参见 [Gate / Msg 构建、配置和验收](docs/GATE_MSG.md)。

### 1. 安装工具并检出源码

安装 Git、Rust（通过 [rustup](https://rustup.rs/) 安装 stable）、C/C++ 工具链、
`curl`、PostgreSQL 16（含 `psql`、`createdb`）和 Redis 7。示例部署脚本使用 `openssl` 命令生成密钥和证书；服务端程序使用 rustls，不链接 OpenSSL。
协议代码生成需要在 `PATH` 上使用 `flatc` **25.12.19**（用 `flatc --version` 确认）。
如需自行构建，使用 CMake 和 [FlatBuffers v25.12.19-2026-02-06-03fffb2](https://github.com/google/flatbuffers/releases/tag/v25.12.19-2026-02-06-03fffb2)：

```bash
git clone --depth 1 --branch v25.12.19-2026-02-06-03fffb2 https://github.com/google/flatbuffers.git
cmake -S flatbuffers -B flatbuffers/build -DFLATBUFFERS_BUILD_TESTS=OFF
cmake --build flatbuffers/build --target flatc --parallel 2
export PATH="$PWD/flatbuffers/build:$PATH"
```

从空的源码目录开始，把三个仓库检出到同一层。下列依赖提交包含拆分部署所需的接入接口，
不要替换为依赖仓库的最新分支头。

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

### 2. 准备编译用库并构建

先启动本地 PostgreSQL 和 Redis。将 `PG_BASE` 设为**不含库名**的本地 PostgreSQL
连接地址，使用可建库的角色。准备两个新库：SQLx 在编译时查询 `privchat_build` 的
表结构，运行库 `privchat` 保持为空，由二进制执行正式迁移。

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

SQL 循环仅用于临时编译库。如需优化构建，给同一条 Cargo 命令加 `--release`，
并把后续的 `target/debug/privchat` 换为 `target/release/privchat`。

迁移 SQL 统一存放在 `crates/privchat-logic/migrations/`。支持符号链接的系统仍可通过根目录的 `migrations` 运行旧脚本。

> **迁移在构建期被编译进二进制。** `crates/privchat-logic/build.rs` 扫描 `crates/privchat-logic/migrations/*.sql`
> （跳过 `000_` 前缀的重置脚本），按文件名排序后生成 `MIGRATIONS` 常量。
> 新增迁移文件后必须重新 `cargo build`，`privchat migrate` 才能应用它——
> 运行期不会读取 SQL 目录。

### 3. 配置本地服务

生成本地 `.env` 和随机密钥（`.env` 已被 git 忽略；完整 key 列表与轮换规则见
[`SECRETS.md`](SECRETS.md)）：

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

以上命令适用于新检出的开发目录。示例仅监听回环地址，使用默认端口
（9001、9080、9880、9090）；请保证端口可用，或修改 `config.toml` 和下方检查命令。

强制必填（任一为空则启动中止，见 `Config::validate`）：`DATABASE_URL`、
`SERVICE_MASTER_KEY`、`REDIS_URL`。此外鉴权需要 JWT 签名配置——HS256 用
`PRIVCHAT_JWT_SECRET`，RS256 用 `PRIVCHAT_JWT_PRIVATE_KEY_PATH` /
`PRIVCHAT_JWT_PUBLIC_KEY_PATH`（生产使用 RS256 + JWKS）。

### 4. 初始化运行库

表结构变更走二进制自带的 `migrate` 子命令——**不是** sqlx-cli。它用
`DATABASE_URL` 连接，创建 `privchat_migrations` 跟踪表，并应用每一条尚未
记录的内嵌迁移：

```bash
./target/debug/privchat --config-file config.toml migrate
```

这是**唯一**受支持的表结构变更方式；生产环境严禁手工执行 SQL。

1.0.0-beta 将发布前的迁移历史收敛为 `001_baseline.sql`（结构）和
`002_data.sql`（初始数据、序列状态）。这是一套**空库初始化基线**，不是旧库
原地升级脚本。需要保留的数据先备份，重新创建测试数据库、重新编译二进制后，
再执行 `privchat migrate`。不能只删除迁移记录或绕过校验和错误。
`crates/privchat-logic/migrations/baseline.json` 记录被替代文件。发布后这两个文件不可修改，新增迁移
从 `003` 开始。两个迁移辅助脚本也统一调用二进制的正式迁移器。

**可选：开发环境整库重置**（仅限开发）：

```bash
set -a && source .env && set +a                              # 为 psql 加载 DATABASE_URL
psql "$DATABASE_URL" -f crates/privchat-logic/migrations/000_drop_all_tables.sql   # 000_ 被 migrate 跳过，仅供开发重置
psql "$DATABASE_URL" -c "DROP TABLE IF EXISTS privchat_migrations;"
./target/debug/privchat --config-file config.toml migrate
```

### 5. 启动并验证服务

```bash
./target/debug/privchat --config-file config.toml
```

在另一个终端进入同一检出目录，检查 PostgreSQL 就绪状态和指标接口：

```bash
(set -a; . ./.env; set +a
 curl --fail --silent --show-error -H "X-Service-Key: $SERVICE_MASTER_KEY" \
   http://127.0.0.1:9090/api/service/system/ready
 curl --fail --silent --show-error -H "Authorization: Bearer $PRIVCHAT_METRICS_TOKEN" http://127.0.0.1:9090/metrics)
```

> 优雅关闭：`SIGINT`（Ctrl-C）或 `SIGTERM` 会停止接受新连接、刷写待落盘的
> presence 状态后干净退出（P1-11）。

## 📋 命令行参数

### 基本参数

```bash
# 显示帮助信息
privchat --help

# 显示版本信息
privchat --version

# 指定配置文件
privchat --config-file config.toml
```

### 常用参数

```bash
# 指定配置文件（推荐）
privchat --config-file config.toml

# 开发模式（自动启用 debug 日志和 pretty 格式）
privchat --dev

# 静默模式（只输出错误）
privchat --quiet
```

> 💡 **提示**: 
> - 其他配置（网络端口、数据库连接、日志文件等）建议通过配置文件或环境变量设置
> - 环境变量会自动从 `.env` 文件加载（如果存在）
> - 详见 [配置文件](#-配置文件) 和 [环境变量](#-环境变量) 部分

### 实用工具

```bash
# 生成默认配置文件
privchat generate-config config.toml

# 验证配置文件
privchat validate-config config.toml

# 显示最终配置（合并后的配置）
privchat show-config
```

## 📝 配置文件

### 创建配置文件

```bash
# 生成默认配置
privchat generate-config config.toml

# 或者复制示例配置
cp config.example.toml config.toml
```

### 配置文件格式

配置文件使用 TOML 格式，支持嵌套结构。**推荐模式**：配置文件中写非敏感配置，敏感信息（密码、密钥等）通过环境变量提供。

**服务配置拆段**：网关使用 `[gateway]`，文件存储与 HTTP 文件服务使用 `[file]`（含 `server_port`、`server_api_base_url`）。未来可扩展 `[msg_server]` 等。

**网关配置模型（listeners 数组）**：网关使用 **listeners 数组**（`[[gateway.listeners]]`），不支持单组 host/port。每项可配置：`protocol`（tcp / websocket / quic）、`host`、`port`；可选：`path`、`compression`（WebSocket）、`tls_cert`、`tls_key`（QUIC/TLS）、`internal`（内网标记）等。便于多监听、per-protocol 参数、未来扩展协议（http2、grpc、unix 等）。

**默认端口规范（PrivChat 官方）**：端口为长期对外契约，不宜随意改动。约定如下：

| 端口 | 协议 | 说明 |
|------|------|------|
| **9001** | TCP/UDP | Gateway（msgtrans / QUIC）— TCP 与 QUIC 同端口，客户端只记 `gateway:9001`，QUIC 优先、TCP fallback |
| **9080** | TCP | WebSocket Gateway（开发环境）；生产可走 9443/wss |
| **9880** | TCP | File HTTP（上传/下载） |
| **9090** | TCP | Service API 独立端口（admin.port），仅供内网访问 |

设计哲学：**900x** = 核心网关/长连，**908x** = HTTP/Web，**909x** = 管理；避免 8080 等 Web 语义，减少与 nginx/ingress 混淆。

#### 推荐配置模式

**config.toml**（配置文件）：
```toml
# 网关：listeners 数组（可多监听、per-protocol 参数）
[gateway]
max_connections = 100000
connection_timeout = 300
heartbeat_interval = 60
use_internal_auth = true

# TCP/QUIC 同端口 9001（客户端只记 gateway:9001）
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

# 文件：存储 + HTTP 文件服务（上传/下载）
[file]
server_port = 9880
server_api_base_url = "http://localhost:9880/api/app"
default_storage_source_id = 0
# [[file.storage_sources]] ...

[cache]
l1_max_memory_mb = 256
l1_ttl_secs = 3600

# Redis 配置：URL 通过环境变量提供
# [cache.redis]
# url = "从环境变量 REDIS_URL 读取"
# pool_size = 10

# 至少配置一个 [[file.storage_sources]]；支持 local 与 s3（S3/OSS/COS/MinIO/Garage）
[[file.storage_sources]]
id = 0
storage_type = "local"
storage_root = "./storage/files"
base_url = "http://localhost:9880/files"

[logging]
level = "info"
format = "compact"
```

**.env**（环境变量文件，包含敏感信息）：
```bash
# 数据库连接（敏感信息）
DATABASE_URL=postgresql://user:password@localhost/privchat

# Redis 连接（敏感信息）
REDIS_URL=redis://127.0.0.1:6379

# JWT 密钥（敏感信息）
PRIVCHAT_JWT_SECRET=your-super-secret-key-minimum-64-chars
```

#### 工作原理

1. **配置文件**：存储非敏感的配置项（端口、路径、日志级别等）
2. **环境变量**：存储敏感信息（密码、密钥、连接字符串等）
3. **优先级**：环境变量会覆盖配置文件中的对应值
4. **自动加载**：系统会自动从 `.env` 文件加载环境变量

> 💡 **提示**: 
> - 配置文件可以提交到版本控制（不包含敏感信息）
> - `.env` 文件应添加到 `.gitignore`（包含敏感信息）
> - 生产环境可以通过容器环境变量或密钥管理系统提供敏感信息
> - 查看完整配置示例：`privchat generate-config config.toml`
> - 实际配置还包含 `[system_message]`（欢迎消息、自动创建会话）、`[security]`（安全模式、速率限制）等，详见仓库内 `config.example.toml`。

### 配置优先级

配置的优先级从高到低：

1. **命令行参数** (最高优先级)
2. **环境变量** (前缀 `PRIVCHAT_`)
3. **配置文件**
4. **默认值** (最低优先级)

## 🌍 环境变量

所有配置项都支持环境变量，使用 `PRIVCHAT_` 前缀。**系统会自动从 `.env` 文件加载环境变量**（如果存在）。

### 自动加载 .env 文件

在项目根目录创建 `.env` 文件，系统会自动加载。**推荐将敏感信息放在 `.env` 文件中**：

```bash
# .env
# 数据库配置（敏感信息，不应提交到版本控制）
DATABASE_URL=postgresql://user:password@localhost/privchat
REDIS_URL=redis://localhost:6379

# 安全配置（敏感信息）
PRIVCHAT_JWT_SECRET=your-super-secret-key-minimum-64-chars

# 可选：其他配置（会覆盖配置文件中的值）
PRIVCHAT_HOST=0.0.0.0
PRIVCHAT_LOG_LEVEL=info
PRIVCHAT_LOG_FORMAT=json
```

> ⚠️ **重要**: `.env` 文件包含敏感信息，务必添加到 `.gitignore`：
> ```bash
> echo ".env" >> .gitignore
> ```

### 手动设置环境变量

```bash
# 基本配置
export PRIVCHAT_HOST=0.0.0.0

# 数据库配置
export DATABASE_URL="postgresql://user:pass@localhost/privchat"
export REDIS_URL="redis://localhost:6379"

# 安全配置
export PRIVCHAT_JWT_SECRET="your-super-secret-key-minimum-64-chars"
```

> 💡 **提示**: 
> - **敏感信息**（如 JWT 密钥）应通过环境变量设置，而不是配置文件
> - `.env` 文件会自动加载，无需手动 `export`
> - 环境变量优先级高于配置文件，适合临时覆盖配置
> - 生产环境建议使用 `.env` 文件或容器环境变量（Docker/Kubernetes）

## 🔧 开发模式

开发模式会自动应用开发友好的设置：

```bash
# 启用开发模式（自动启用 debug 日志和 pretty 格式）
privchat --dev
```

开发模式会自动：
- 设置日志级别为 `debug`
- 设置日志格式为 `pretty`（便于阅读）
- 启用详细输出

> 💡 **提示**: 开发模式下会自动加载 `.env` 文件（如果存在），方便本地开发配置。

## 📊 监控

- **健康检查**：管理端口的 `GET /api/service/system/health` 检查存活，`GET /api/service/system/ready` 检查 PostgreSQL 和已配置的 Logic 写者。两者均要求 `X-Service-Key`。
- **Prometheus 指标**：已实现 HTTP GET `/metrics`（内网管理端口，默认 9090），暴露：
  - `privchat_connections_current`：当前连接数（Gauge）
  - `privchat_rpc_total{route="..."}`：RPC 调用次数（Counter）
  - `privchat_rpc_duration_seconds{route="..."}`：RPC 耗时（Histogram）
  - `privchat_messages_sent_total`：发送消息总数（Counter）
- 抓取示例：`curl -H "Authorization: Bearer $PRIVCHAT_METRICS_TOKEN" http://localhost:9090/metrics`；生产可配置 Prometheus scrape 与 Grafana 面板。
- 启动前用 `openssl rand -hex 32` 生成独立的 `PRIVCHAT_METRICS_TOKEN`。缺失、非法或复用管理密钥时关闭抓取接口。管理端口限内网访问，跨机抓取需加密。

### Admin API（管理接口）

服务接口使用独立端口（配置项 `admin.port`，默认 9090），使用 `X-Service-Key` 认证：

- `POST/GET /api/service/users`、`/api/service/users/{user_id}` - 用户管理
- `GET/DELETE /api/service/groups`、`/api/service/groups/{group_id}` - 群组管理
- `POST/GET /api/service/friendships`、`/api/service/friendships`、`/api/service/friendships/user/{user_id}` - 好友关系
- `GET /api/service/login-logs`、`/api/service/devices`、`/api/service/stats/*`、`/api/service/messages` 等

详见 `scripts/README.md` 与 `scripts/test_admin_api.py`。

## 🛡️ 安全最佳实践

### 生产环境配置

```bash
# 生产环境推荐配置方式
# 1. 通过配置文件设置大部分配置
privchat --config-file /etc/privchat/production.toml

# 2. 通过环境变量设置敏感信息
export PRIVCHAT_JWT_SECRET="$(openssl rand -hex 32)"
export DATABASE_URL="postgresql://user:pass@localhost/privchat"
export REDIS_URL="redis://localhost:6379"

# 3. 启动服务器（自动加载 .env 文件）
privchat --config-file /etc/privchat/production.toml
```

> 💡 **提示**: 生产环境应通过配置文件管理配置，敏感信息使用环境变量，命令行参数仅用于指定配置文件和运行环境。

### 环境变量文件

创建 `.env` 文件（包含敏感信息）：

```bash
# .env
# 数据库配置（敏感信息）
DATABASE_URL=postgresql://user:password@localhost/privchat
REDIS_URL=redis://localhost:6379

# 安全配置（敏感信息）
PRIVCHAT_JWT_SECRET=your-super-secret-key-minimum-64-chars

# 可选：其他配置
PRIVCHAT_LOG_LEVEL=info
PRIVCHAT_LOG_FORMAT=json
```

> 💡 **提示**: 
> - 配置文件（`config.toml`）存储非敏感配置，可以提交到版本控制
> - `.env` 文件存储敏感信息，应添加到 `.gitignore`
> - 生产环境可以通过容器环境变量或密钥管理系统提供这些值

## 🐳 Docker 部署

### Dockerfile

以下为单体运行镜像示例。先在与镜像架构及系统库兼容的 Linux 环境，按快速开始构建 Release 产物。仅打包运行文件，挂载配置和证书，另行执行迁移。拆分部署按上方手册分别打包 Gate 与 Msg，内部端口不要暴露到公网。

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
      - "9080:9080"  # WebSocket Gateway
      - "9880:9880"  # HTTP 文件服务（上传/下载）
    environment:
      # 敏感信息通过环境变量提供
      - DATABASE_URL=postgresql://user:pass@postgres/privchat
      - REDIS_URL=redis://redis:6379
      - PRIVCHAT_JWT_SECRET=${PRIVCHAT_JWT_SECRET}  # 从宿主机环境变量读取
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

## 📈 性能调优

### 系统级优化

```bash
# 增加文件描述符限制
echo "fs.file-max = 2000000" >> /etc/sysctl.conf
echo "net.core.somaxconn = 65535" >> /etc/sysctl.conf

# 应用配置
sysctl -p
```

### 服务器配置

```bash
# 高性能配置（端口与默认 config 一致时可省略 --tcp-port/--ws-port）
privchat \
  --max-connections 1000000 \
  --worker-threads 16 \
  --tcp-port 9001 \
  --ws-port 9080 \
  --enable-metrics
```

## 🚨 故障排除

### 常见问题

1. **端口占用**
   ```bash
   # 检查端口占用
   lsof -i :8001
   
   # 使用不同端口
   privchat --tcp-port 9080
   ```

2. **权限问题**
   ```bash
   # 使用非特权端口
   privchat --tcp-port 8001 --ws-port 8002
   ```

3. **配置文件错误**
   ```bash
   # 验证配置文件
   privchat validate-config config.toml
   
   # 查看最终配置
   privchat show-config
   ```

### 调试模式

```bash
# 启用详细日志
privchat --log-level trace --log-format pretty

# 开发模式调试
privchat --dev -vv
```

## 🏗️ 功能模块

PrivChat Server 采用模块化架构，各模块职责清晰、独立可测：

```
privchat/
├── 🔐 认证模块 (auth)          - JWT认证、设备管理、Token撤销
├── 💬 消息模块 (message)        - 消息发送、接收、路由、存储
├── 👥 好友模块 (contact)        - 好友关系、申请审批、黑名单
├── 👨‍👩‍👧‍👦 群组模块 (group)          - 群组管理、成员管理、权限系统
├── 🔍 搜索模块 (search)         - 用户搜索、消息搜索、隐私过滤
├── 💾 存储模块 (storage)        - PostgreSQL持久化、Repository层
├── 📦 缓存模块 (cache)          - L1内存缓存、L2 Redis缓存
├── 📁 文件模块 (file)           - 文件上传、Token管理、URL验证；多存储源（local + S3/OSS/COS/MinIO，OpenDAL）
├── 🔔 通知模块 (notification)   - 系统通知、事件驱动、推送
├── 👁️ 在线状态 (presence)       - 在线状态聚合、状态查询、realtime 投递
├── 🔒 隐私模块 (privacy)        - 隐私设置、来源验证、权限控制
├── 🛡️ 安全模块 (security)       - 速率限制、IP黑名单、防刷机制
├── 📊 监控模块 (monitoring)     - Prometheus指标、健康检查
└── 🚀 传输层 (transport)        - TCP/WebSocket/QUIC多协议支持
```

### 核心技术栈

| 层级 | 技术选型 | 说明 |
|------|---------|------|
| **传输层** | msgtrans (TCP/WS/QUIC) | 自研高性能传输框架 |
| **应用层** | Tokio + Async Rust | 异步运行时，高并发支持 |
| **存储层** | PostgreSQL + sqlx | 关系型数据库，强一致性 |
| **缓存层** | Redis + 内存缓存 | 两级缓存，极致性能 |
| **消息队列** | Redis Pub/Sub | 事件驱动，解耦模块 |
| **监控** | Prometheus + tracing | 指标采集、结构化日志（分布式追踪导出未接入）|

## 📋 功能列表

### 📊 SDK 与服务器端功能对齐情况

**当前对齐度：核心链路高度对齐，但不再写成全量 100%。**

核心 IM 工作流已经覆盖；下面的状态以当前代码和测试结果为准，避免继续沿用旧的“26/26 阶段全通过”口径。

| SDK 功能类别 | SDK 实现 | 服务器端 RPC | 对齐状态 | 备注 |
|-------------|---------|-------------|---------|------|
| **账号管理** | ✅ | ✅ | 稳定 | register, login, refresh, 统一 Token API、设备会话 |
| **消息发送** | ✅ | ✅ | 稳定 | 文本/附件发送、回显、去重、持久化 |
| **消息查询** | ✅ | ✅ | 稳定 | history、read state、entity sync、全文搜索（`message/history/search`）|
| **消息操作** | ✅ | ✅ | 稳定 | revoke、reaction add/remove/list/stats |
| **会话管理** | ✅ | ✅ | 稳定 | entity/sync_entities + 客户端本地 get_channels；pin/hide/mute/direct |
| **好友管理** | ✅ | ✅ | 稳定 | apply/accept/reject/recall/remove/alias/tombstone sync |
| **群组管理** | ✅ | ✅ | 稳定 | create、成员、角色、设置、二维码入群、审批 |
| **在线状态** | ✅ | ✅ | 稳定 | 当前态查询 + `presence_changed` 实时投递 |
| **输入状态** | ✅ | ✅ | 稳定 | typing 发送 + 服务端限频 |
| **文件上传/下载** | ✅ | ✅ | 大部分完成 | upload token、HTTP 上传下载、本地 + S3 兼容多后端；配额/回调扩展待完善 |
| **同步机制** | ✅ | ✅ | 大部分完成 | pts、幂等、间隙检测、Commit Log、缓存、fan-out；权限校验和清理仍需收口 |
| **设备管理** | ✅ | ✅ | 稳定 | list、revoke、revoke_all、update_name、kick |
| **搜索功能** | ✅ | ✅ | 大部分完成 | 用户搜索、二维码搜索；消息全文/高级搜索待做 |
| **隐私设置** | ✅ | ✅ | 稳定 | get/update、来源验证 |
| **黑名单** | ✅ | ✅ | 稳定 | add/remove/list/check |
| **扫码登录** | ✅ | ✅ | 稳定 | unauth create_scene、scan/confirm/reject 状态机、推送链路 |
| **Bot follow** | ✅ | ✅ | 稳定 | account/bot/follow、unfollow、关系持久化、server-event |
| **Channel Transfer** | ✅ | ✅ | 稳定 | wire 层校验 + server-event 派发 |
| **Push** | ✅ | ✅ | 大部分完成 | planner/worker，支持 APNs、FCM、HMS、小米、OPPO、vivo、联想、中兴、魅族（`src/push/provider/` 下 9 个 provider）|

**同步机制说明**：
- ✅ **核心已实现**：pts 分配、幂等性检查、间隙检测、Commit Log、缓存、fan-out、批量查询
- ✅ **路由注册**：`sync/submit`, `sync/get_difference`, `sync/get_channel_pts`, `sync/batch_get_channel_pts`, `sync/session_ready`
- ✅ **已收口**：`sync/submit` 频道权限校验（与 wire 发送路径共用 `authorize_send_to_channel`——
  此前是手抄的一份子集，漏了角色权限、`allow_member_post`、拉黑、好友与隐私，
  被拉黑的人能从这条路发出去）、离线过期消息清理（`offline_worker` 每 24h）
- ⚠️ **仍需收口**：在线用户 Redis 移除、集成测试刷新

**同步机制工作流程**：
1. **客户端连接时**：SDK 自动触发初始同步（`batch_sync_channels`），拉取所有频道的差异
2. **实时推送**：已提交消息通过 dispatch outbox 和 WebSocket 投递给在线用户
3. **离线队列**：离线用户的消息加入离线队列，上线时自动推送
4. **间隙检测**：SDK 收到推送消息后自动检测 pts 间隙，如有间隙则自动触发补齐同步
5. **手动同步**：用户可随时调用 `sync_channel()` 或 `sync_all_channels()` 进行手动同步

**服务端推送机制**：
- ✅ **实时推送**：通过 `CommittedTimelineDeliveryService` → `MessageRouter` → `ConnectionManager` 投递给在线用户
- ✅ **离线队列**：使用 `OfflineQueueService` 管理离线消息，用户上线时自动推送
- ✅ **统一投递**：已提交 timeline 事件通过 dispatch outbox → `MessageRouter` → `ConnectionManager` 投递；PTS/Commit Redis 缓存仅用于差异同步

**旧 README 快照后新增的服务端能力**：
- ✅ 统一服务 Token API：`/api/service/auth/{issue,refresh,introspect,revoke}` + JWKS
- ✅ Web/PC 扫码登录：unauth RPC `qr_login/create_scene` + HTTP scan/confirm/reject 流程
- ✅ 用户/群永久 `qr_key` 与 QR URL builder
- ✅ Bot follow/unfollow 与通用 server-event dispatch
- ✅ Room subscribe ticket 与 Channel Transfer send endpoint
- ✅ 多厂商离线 Push provider 管线
- ✅ Prometheus `/metrics` 端点与连接/RPC/投递等核心指标

**架构优化（2026-01-27）**：
- ✅ 删除 `channel/create` - 会话通过好友/群组操作自动创建
- ✅ 删除 `channel/join` - 加入群组时自动创建会话
- ✅ `channel/delete` → `channel/hide` - 改为本地隐藏操作，不删除好友/群组关系
- ✅ 新增 `channel/mute` - 用户个人通知偏好设置（适用于私聊和群聊）
- ✅ 统一 Channel 模型 - 合并会话列表字段和频道信息字段

### ✅ 已完成功能

#### 认证与连接
- ✅ JWT 认证：自签 JWT + refresh token + 设备管理 + Token 撤销
- ✅ 统一 Token API：issue / refresh / introspect / revoke / JWKS
- ✅ 登录验证：`AuthorizationRequest`/`AuthorizationResponse` 已实现
- ✅ 多设备支持：SessionManager 支持多设备在线
- ✅ 心跳机制：PingRequest/PongResponse 已实现
- ✅ 连接管理：连接状态跟踪和管理
- ✅ unauth connecting session watchdog
- ✅ 设备管理：`device/list`, `device/revoke`, `device/update`

#### 消息系统
- ✅ 发送消息：`SendRequest`/`SendResponse` 已实现
- ✅ 接收消息：`RecvRequest`/`RecvResponse` 已实现
- ✅ 消息路由：MessageRouter 实现消息分发
- ✅ 离线消息：事件驱动推送，连接时自动推送（Phase 13 测试通过）
- ✅ 消息存储：MessageHistoryService + PostgreSQL 持久化
- ✅ 消息查询：`message/history/get` 支持分页查询（Phase 11 测试通过）
- ✅ 消息撤回：`message/revoke` 支持2分钟撤回（Phase 12 测试通过）
- ✅ 消息@提及：支持@用户和通知机制（Phase 19 测试通过）
- ✅ 消息回复：支持引用消息回复（Phase 16 测试通过）
- ✅ 消息 Reaction：完整的点赞/表情反应系统（Phase 17 测试通过）
  - ✅ `message/reaction/add` - 添加反应
  - ✅ `message/reaction/remove` - 移除反应
  - ✅ `message/reaction/list` - 获取反应列表
  - ✅ `message/reaction/stats` - 获取反应统计
- ✅ 消息回显：异步发送回显，避免阻塞
- ✅ 消息去重：服务端和客户端双重去重机制

#### 好友系统
- ✅ 好友申请：`contact/friend/apply` (带来源验证)
- ✅ 接受申请：`contact/friend/accept` (返回来源信息)
- ✅ 好友列表：`contact/friend/list`
- ✅ 删除好友：`contact/friend/remove`
  - 删除好友是“关系删除 + friend entity tombstone 收敛”
  - 服务端通过 `sync_entities("friend")` 下发 `deleted=true` tombstone
  - 客户端收到后删除本地 `friend` 行；不会通过“静默少一行”自行猜测删除
- ✅ 待处理申请：`contact/friend/pending`
- ✅ 黑名单管理：`contact/blacklist/add`, `remove`, `list`, `check`
- ✅ 消息拦截：自动拦截黑名单用户消息
- ✅ 非好友消息：支持非好友发送消息（可配置）

#### 群组功能
**基础功能**:
- ✅ 创建群组：`group/group/create`
- ✅ 群组信息：`group/group/info`
- ✅ 群组列表：`group/group/list`
- ✅ 添加成员：`group/member/add`
- ✅ 移除成员：`group/member/remove`
- ✅ 成员列表：`group/member/list`
- ✅ 退出群组：`group/member/leave`

**高级功能**:
- ✅ 角色管理：Owner, Admin, Member 三级角色
- ✅ 转让群主：`group/role/transfer_owner`
- ✅ 设置管理员：`group/role/set`
- ✅ 权限系统：9项细粒度权限
- ✅ 禁言功能：`group/member/mute`, `unmute`
- ✅ 全员禁言：`group/settings/mute_all`
- ✅ 群设置管理：`group/settings/get`, `update`
- ✅ 群二维码：`group/qrcode/generate`, `join`
- ✅ 加群审批：`group/approval/list`, `handle`

#### 消息状态
- ✅ 已读标记：`message/status/read_pts`（read_pts 单一路径）
- ✅ **按 pts 推进已读**：`message/status/read_pts`（推荐，O(1)，见 [READ_RECEIPT_PTS_MODEL](../privchat-docs/_archive/legacy/design--READ_RECEIPT_PTS_MODEL.md)）
- ✅ 未读计数：`message/status/count`
- ✅ 已读列表：`message/status/read_list`
- ✅ 已读统计：`message/status/read_stats`

#### 在线状态
- ✅ 当前态查询：`presence/status/get`
- ✅ 实时变化投递：复用现有 `channelId` 发布订阅（`topic = "presence_changed"`）
- ✅ 在线状态聚合状态存储

#### 输入状态
- ✅ 输入状态发送：`typing/send`（Phase 22 测试通过）
- ✅ 输入状态接收：实时推送
- ✅ 输入状态统计（Phase 25 测试通过）

#### 系统通知与 Push
- ✅ 好友申请通知（Phase 23 测试通过）
- ✅ 群邀请通知
- ✅ 群踢出通知
- ✅ 消息撤回通知
- ✅ 系统消息通知
- ✅ Push Planner / Worker + 多厂商 provider

#### 搜索与隐私
- ✅ 用户搜索：`account/search/query` (模糊搜索，带隐私过滤)
- ✅ 二维码搜索：`account/search/by-qrcode`
- ✅ 用户详情：`account/user/detail` (带来源验证)
- ✅ 名片分享：`account/user/share_card`
- ✅ 隐私设置：`account/privacy/get`, `account/privacy/update` (完整的隐私设置系统)
- ✅ 来源验证：严格的来源验证机制

#### 文件上传/下载
- ✅ `file/request_upload_token` - 请求上传令牌（RPC 控制面）
- ✅ `file/upload_callback` - 上传回调（RPC 控制面）
- ✅ `file/validate_token` - 验证令牌（内部 RPC）
- ✅ HTTP 文件服务器 - 文件上传/下载（数据面，端口 9880）
- ✅ **多存储源** - 本地 FS + S3/OSS/COS/MinIO/Garage（OpenDAL 统一 API，按 `default_storage_source_id` 选择）
- ✅ Token 管理 - 上传令牌生成和验证
- ✅ URL 验证 - 文件 URL 安全验证

#### 设备管理
- ✅ `device/list` - 获取设备列表
- ✅ `device/revoke` - 撤销设备
- ✅ `device/revoke_all` - 撤销所有设备
- ✅ `device/update_name` - 更新设备名称
- ✅ `device/kick_device` - 踢出设备
- ✅ `device/kick_other_devices` - 踢出其他设备

#### pts 同步机制
**核心特性**：
- ✅ 时间线提交时按频道分配 PTS
- ✅ MessageWithPts：带 pts 的消息结构
- ✅ DeviceSyncState：设备同步状态
- ✅ OfflineQueueService：离线消息队列服务（Redis List，100条上限）
- ✅ UnreadCountService：未读计数服务（独立存储）
- ✅ 增量同步：连接时自动推送离线消息
- ✅ 批量推送：支持批量推送逻辑（100条限制）

**高级特性** ⭐：
- ✅ 按发送者、设备和非零 local_message_id 去重
- ✅ **间隙检测**：自动检测客户端和服务端的 pts 间隙
- ✅ Logic 校验访问权限，从 PostgreSQL 读取历史，按需合并 Raft 已应用的日志。Redis 仍用于离线队列和未读缓存。
- ✅ **Commit Log**：完整的提交日志系统，支持历史查询
- ✅ **Fan-out 机制**：实时推送给在线用户
- ✅ **批量查询**：支持批量获取多个频道的 pts

**RPC 接口**：
- ✅ `sync/get_channel_pts` - 获取频道 pts（已注册，完整实现）
- ✅ `sync/get_difference` - 获取差异（已注册，完整实现，带缓存优化）
- ✅ `sync/submit` - 客户端提交命令（含频道权限校验，与 wire 发送路径同一实现）
- ✅ `sync/batch_get_channel_pts` - 批量获取频道 pts（已注册，批量查询优化）

#### QR、服务 API 与跨服务集成
- ✅ Web/PC 扫码登录 scene lifecycle 与 unauth push pipeline
- ✅ 用户/群二维码 `qr_key` 持久化与 URL builder
- ✅ Bot follow/unfollow + server-event 通知
- ✅ Channel Transfer wire 层能力与 `/api/service/transfer/send`
- ✅ Room subscribe ticket issuer
- ✅ 通用 server-event envelope，用于通知 downstream application module

### ⚠️ 部分实现功能

#### 消息类型
- ✅ 基础类型：Text, Image, Audio, Video, File, Location, System
- ✅ 消息类型设计：已完成消息类型设计（单条转发、批量转发、占位符规则）
- ⚠️ Payload 解析：当前直接转字符串，需要解析为 content + metadata
- ❌ 高级类型：名片、表情包、红包、转账、H5链接分享等未实现

#### 文件存储
- ✅ 文件上传 Token 管理
- ✅ 文件 URL 验证
- ✅ **多存储源**：本地 FS + S3/OSS/COS/MinIO/Garage（OpenDAL，`[[file.storage_sources]]` 配置）
- ✅ **分片续传上传**：`/api/app/files/chunk`，manifest 逐片摘要、按几何量对账、
  S3 multipart 透传；秒传按内容摘要认领，重发已知文件不传字节
- ✅ **附件加密 v1**：每文件独立内容密钥、密文对象，`file/get_url` 只把密钥交给
  有权限的频道成员（见 `ATTACHMENT_ENCRYPTION_SPEC`）。旧明文对象仍可读
  （`encryption_version=0`，不返回密钥）
- ⚠️ 表情包存储：RPC 接口完成，存储功能缺失
- ✅ **图片压缩与缩略图**：SDK 已实现（图片默认缩略图、视频钩子 Thumbnail/Compress，收到消息后自动下载缩略图）
- ⚠️ 上传回调、用户配额、媒体后处理/内容审核 hook 仍需完善

#### 数据持久化
- ✅ PostgreSQL 数据库：已实现完整持久化层
- ✅ Repository 层：user_repo, message_repo, channel_repo, device_repo
- ✅ 数据库迁移：crates/privchat-logic/migrations/001_baseline.sql
- ✅ **所有业务逻辑已使用数据库**：
  - ✅ 消息存储：所有消息通过 `message_repository.create()` 保存到数据库
  - ✅ 会话管理：所有会话通过 `channel_repository.create()` 保存到数据库
  - ✅ 用户管理：所有用户数据通过 `user_repository` 保存到数据库
- ✅ 内存缓存层：MessageHistoryService、ChannelService 缓存用于性能优化（快速查询）
- ✅ 架构模式：数据库持久化 + 内存缓存（双重存储，性能优化）
- ⚠️ 性能优化：索引优化、查询优化待完善

### ✅ 已完成的高级功能

#### 消息增强功能
- ✅ **消息@提及** (Phase 19 测试通过)
  - @用户解析
  - @通知机制
  - 数据库存储和查询

- ✅ **消息引用/回复** (Phase 16 测试通过)
  - 引用消息结构
  - 消息回复功能
  - 回复消息展示

- ✅ **消息点赞/Reaction** (Phase 17 测试通过)
  - Reaction 数据结构
  - Reaction RPC（add, remove, list, stats）
  - 完整的反应系统

#### 状态管理功能
- ✅ **在线状态管理** (Phase 21, 24 测试通过)
  - `batch_status(user_ids)`
  - `presence_changed` 按 `channelId` 投递
  - user-scoped 聚合 + channel-scoped realtime delivery

- ✅ **输入状态** (Phase 22 测试通过)
  - 输入状态发送
  - 输入状态接收
  - 输入状态统计

#### 系统功能
- ✅ **系统通知** (Phase 23 测试通过)
  - 5种通知类型
  - 通知定义和序列化
  - 通知推送机制

- ✅ **持久化层** (95% 完成)
  - PostgreSQL 数据表设计
  - sqlx Repository 层
  - 消息历史分页查询
  - 数据迁移工具

- ✅ **监控和日志** (基础完成)
  - Tracing 结构化日志
  - 日志级别控制
  - 性能监控埋点

### ⚠️ 部分实现功能

- ⚠️ **同步机制**（主链路完成，仍需 hardening）
  - ✅ `sync/get_channel_pts` - 获取频道 pts（已注册，完整实现）
  - ✅ `sync/get_difference` - 获取差异（已注册，完整实现，带缓存优化）
  - ✅ `sync/submit` - 客户端提交命令（含频道权限校验，与 wire 发送路径同一实现）
  - ✅ `sync/batch_get_channel_pts` - 批量获取频道 pts（已注册，批量查询优化）
  - ⚠️ 在线用户 Redis 移除、离线过期消息清理、集成测试刷新仍需处理

- ✅ **会话管理功能**（主链路完成）
  - ✅ 会话列表：由 `entity/sync_entities` 同步，客户端本地 `get_channels`（无 `channel/list` RPC）
  - ✅ `channel/direct/get_or_create` - 获取或创建私聊会话
  - ✅ `channel/pin` - 置顶会话（已实现）
  - ✅ `channel/hide` - 隐藏会话（本地隐藏操作，已实现）
  - ✅ `channel/mute` - 静音会话（用户个人通知偏好，已实现）
  - ✅ 自动创建机制：接受好友请求时自动创建私聊会话，加入群组时自动创建群聊会话
  - ✅ 统一 Channel 模型：合并会话列表和频道信息字段

- ✅ **读状态（read_pts）模型**（协议层正确模型）
  - ✅ 已读推进 `message/status/read_pts`（read_pts 单一路径）
  - ✅ **按 pts 推进已读** `message/status/read_pts`（O(1) 存储/广播，天然幂等、单调）
  - ✅ 服务端 per-user per-channel `last_read_pts`，广播 `UserReadEvent`
  - ❌ 不提供「批量 message_id」RPC（避免 O(n) 负载；本地 UI 可保留批量写本地存储）

- ⚠️ **性能优化** (部分完成)
  - ✅ 两级缓存策略
  - ✅ 数据库连接池
  - ⚠️ 消息批量发送优化
  - ⚠️ 查询索引优化

### ❌ 待实现功能

#### P0 - 核心功能增强
1. **测试与示例刷新** ⭐⭐⭐⭐⭐
   - 修复 FlatBuffers/transfer 重构后过期的 integration tests 和 examples
   - 保持 `cargo test --lib` 通过，并恢复完整 `cargo test --no-fail-fast`

2. **会话管理优化** ⭐⭐⭐⭐ ✅ (已完成)
   - ✅ 删除 `channel/create` - 会话通过好友/群组操作自动创建
   - ✅ 删除 `channel/join` - 加入群组时自动创建会话
   - ✅ `channel/delete` → `channel/hide` - 改为本地隐藏操作
   - ✅ 新增 `channel/mute` - 用户个人通知偏好设置
   - ✅ 统一 Channel 模型 - 合并会话列表和频道信息字段

3. **同步 hardening** ⭐⭐⭐⭐⭐
   - 完成在线用户 Redis 移除与离线过期消息清理

4. **读状态（read_pts）** ⭐⭐⭐⭐⭐ ✅ 已按正确模型实现
   - ✅ `message/status/read_pts`：按 pts 推进已读（协议层唯一推荐入口）
   - ✅ 服务端只维护 `last_read_pts`（per-user per-channel），O(1) 更新
   - ✅ 广播 `UserReadEvent { user_id, channel_id, read_pts }`，O(1)

#### P1 - 高级功能
2. **完整监控系统** ⭐⭐⭐
   - Prometheus metrics 完善
   - 分布式追踪
   - 告警规则配置
   - 监控 Dashboard

3. **网络质量优化** ⭐⭐
   - 连接质量监控
   - 自动重连优化
   - 指数退避重试
   - 弱网模式

#### P2 - 性能优化
4. **高级性能优化** ⭐⭐
   - 消息批量发送优化
   - 数据库查询索引优化
   - 缓存预热机制
   - 慢查询优化

## 📊 项目状态

### 完成度概览

- **服务端核心功能覆盖度**: 高（核心 IM 能力处于 95%+ 区间，但不以 99% 标注）
- **SDK 完成度**: 95% ✅ (所有核心功能完成，媒体预处理/缩略图已实现)
- **生产就绪度**: 进行中。缺口是**运维侧**而非功能侧——`/metrics` 与结构化 tracing
  （`tracing` + `tracing-subscriber` JSON + `tracing-appender`）已就位，仍需验证生产环境的 Grafana
  展示与告警送达，并完成分布式追踪导出（尚无 OpenTelemetry 依赖）、长时压测、备份与容灾。
- **测试状态**: 单元测试跑 `cargo test --lib`；依赖数据库的集成测试（`tests/*_db_test.rs`）需要
  `PRIVCHAT_TEST_DATABASE_URL` 或 `DATABASE_URL`，**缺库时是失败而不是跳过**——跳过却记
  「通过」的绿灯证明不了 SQL 契约。完整 `cargo test --no-fail-fast` 仍有过期测试/示例需修复。
  （此处刻意不写通过数：那种数字几天就过期，然后开始误导人。）
- **SDK-服务器对齐度**: 核心链路高度对齐，媒体/表情包持久化/生产运维能力继续跟进
- **RPC 路由面**: 见[路由注册](src/rpc/mod.rs)，覆盖 account、
  message、group、friend、channel、sync、file、device、presence、QR、sticker、blacklist、bot

> **2026-08-24 的教训**：所有健康信号可以全绿而服务不可用——systemd `active`、端口
> LISTEN、HTTP 登录都正常，却连续 13.4 小时没有任何会话能连上。只证明「进程还在」的
> 存活检查不够用：服务端每分钟打一行 `📊 服务器统计: 在线会话=N`，**持续为 0 就该告警**。
> 根因在上游（边缘 nginx 把裸 TCP 网关放在 `http {}` 而非 `stream {}` 转发，第一个包被
> 污染），见 `privchat-docs/spec/06-ops/DEPLOYMENT_SPEC.md` §12.1.1。

### 各模块完成度

| 模块 | 状态 | 备注 |
|------|------|------|
| **核心消息功能** | 稳定 | 发送、接收、撤回、@提及、回复、Reaction、去重 |
| **消息类型支持** | 大部分完成 | 常见类型已支持；富 payload 解析和高级类型待完善 |
| **离线消息** | 大部分完成 | 队列、推送链路与 24h 过期清理均已完成；压测待补 |
| **认证系统** | 稳定 | JWT、refresh token、设备管理、统一服务 Token API |
| **会话管理** | 稳定 | entity sync、direct get/create、pin、hide、mute |
| **已读回执** | 稳定 | `read_pts`、count、read_list、read_stats |
| **群组管理** | 稳定 | 成员、角色、设置、二维码入群、审批 |
| **文件存储** | 大部分完成 | 本地 + S3 兼容 OpenDAL、分片续传、附件加密 v1；配额/回调 hook 待补 |
| **好友系统** | 稳定 | 申请生命周期、alias、黑名单、tombstone sync |
| **在线状态** | 稳定 | user 聚合 + realtime delivery |
| **输入状态** | 稳定 | 发送、接收、限频 |
| **系统通知 / Push** | 大部分完成 | 通知与多厂商 Push provider 已接入，生产验证待补 |
| **扫码登录** | 稳定 | scene 状态机与 unauth push pipeline |
| **Bot follow** | 稳定 | follow/unfollow、关系持久化、server-event |
| **Channel Transfer** | 稳定 | wire 校验 + server-event dispatch |
| **表情包** | 部分实现 | package/list/detail RPC；持久化存储待完善 |
| **搜索功能** | 稳定 | 用户/二维码搜索 + 消息全文搜索 |
| **pts 同步机制** | 大部分完成 | 主链路完成；权限校验、清理和测试刷新待补 |
| **消息去重** | 稳定 | 服务端 + SDK 双重去重 |
| **持久化** | 大部分完成 | PostgreSQL + Repository + migrations；索引/查询调优待补 |

### 生产环境检查清单

**必须完成** ✅/❌:
- ✅ 持久化层 (PostgreSQL) - 95% 完成
- ✅ 消息去重机制（服务端 + SDK）
- ✅ 认证和授权
- ✅ 消息加密传输
- ⚠️ 监控和告警（基础完成，需完善）
- ✅ 日志系统（Tracing 结构化日志）
- ✅ 错误处理
- ⚠️ 功能测试（库单测通过；全量集成测试需刷新）
- ❌ 压力测试
- ❌ 灾难恢复方案
- ❌ 数据备份策略

**建议完成** ✅/❌:
- ✅ 消息撤回
- ✅ 已读回执
- ✅ 离线消息主链路
- ✅ 群组管理
- ✅ 消息@提及
- ✅ 消息引用/回复
- ✅ 消息 Reaction
- ✅ 在线状态
- ✅ 输入状态
- ⚠️ 表情包（RPC完成，存储待完善）
- ✅ 读状态 read_pts（`message/status/read_pts` 已实现，不采用批量 message_id RPC）
- ❌ 消息编辑（安全考虑：不实现，采用"撤回+重发"方案）

## 🚀 路线图

> 做完的条目会从这里移走——一份还列着已完成工作的路线图没法用来排期，
> 也会让人不再相信文件其余部分。上次对照源码核对：2026-08-25。
>
> 本节此前拆成「未来规划功能 / 后续计划 / 项目进度跟踪」三份，同一批工作按
> P0-P3、Phase 1-5、进度条各写了一遍，三份各自过期。现在只保留这一份。

### 近期 (P0) — 缺口在运维，不在功能

1. [单区告警与看板](docs/REGIONAL_RAFT.md#单区指标采集与告警)已提供采集示例与规则。持续有流量的集群启用 `expect_traffic="true"` 后，在线会话连续五分钟为零会告警。上线前需核验面板展示和切主期间的实际通知送达。
2. **集成测试刷新**：协议与 transfer 重构后部分测试/示例仍需更新
3. **长时压测与调优**：harness 已有（`scripts/pre-loadtest-check.sh`、`scripts/ci_gate.sh`），
   缺的是长跑 soak 与 DB/查询/缓存/连接池调优
4. **分布式追踪导出**：`tracing` 已接，OpenTelemetry 导出未接

### 短期 (P1)

- [ ] **消息置顶** — 群组与私聊
- [ ] **消息转发优化** — 批量转发、转发链追踪
- [ ] **语音消息** — 语音转文字、播放进度同步
- [ ] **文件预览** — Office / PDF 在线预览
- [ ] **群增强** — 群公告、投票、群文件、子频道
- [ ] **表情包持久化** — RPC 已有，当前是内存实现
- [ ] **上传配额与回调增强**
- [x] **消息搜索** — 全文搜索（`message/history/search`）已完成；高级过滤待做
- [x] **图片处理** — SDK 缩略图（默认 0.25）+ 发送前可选压缩；服务端 S3/OSS
- [x] **视频处理** — SDK 钩子（Thumbnail/Compress）+ 收到后自动下载缩略图

### 中期 (P2)

- [ ] **音视频扩展** — 真机验收、屏幕共享、录制
- [ ] **消息正文 E2EE** — Signal 协议、X3DH、Double Ratchet、安全码、密聊、阅后即焚。
      注意**附件加密已经交付**（每文件内容密钥、密文对象、`file/get_url` 仅向有权限的
      成员释放密钥，见 `ATTACHMENT_ENCRYPTION_SPEC`），这里指的是消息正文。
- [ ] **机器人生态** — webhook、`/命令`、自动回复、定时任务、模板
      （follow/unfollow 与 service protocol 已完成）
- [ ] **企业能力** — 组织架构、权限、审计、SSO、导出、管理后台

### 长期 (P3)

- [ ] Msg 跨区复制、跨区路由、区域故障转移、CDN
- [ ] AI：翻译、内容审核、推荐、助手、语音转写、OCR
- [ ] 传输压缩、连接池、多级缓存、负载均衡、水平扩展

### 里程碑


| 时间 | 里程碑 | 目标 | 状态 |
|------|--------|------|------|
| **2026 Q1** | ✅ 核心功能成型 | 消息、好友、群组、同步、@提及、回复、Reaction 主链路完成 | **已完成** ✅ |
| **2026 Q2** | 🎯 生产就绪收口 | 测试刷新、监控告警、压力测试、同步/离线 hardening | **进行中** 🔄 |
| **2026 Q3** | 📱 用户体验提升 | 媒体处理、搜索优化、消息置顶、表情包存储 | **计划中** 📋 |
| **2026 Q4** | 🔒 企业级功能 | E2EE、通话扩展、机器人系统 | **计划中** 📋 |
| **2027 Q1** | 🌍 全球化部署 | Msg 跨区容灾、AI集成、性能优化 | **计划中** 📋 |

## 📚 相关文档

### 核心设计文档（见仓库内 privchat-docs）
- **[OFFLINE_SPEC.md](../privchat-docs/spec/02-server/OFFLINE_SPEC.md)** - 离线消息规范
- **[SEARCH_SPEC.md](../privchat-docs/spec/05-feature/SEARCH_SPEC.md)** - 搜索规范
- **[DEPLOYMENT_SPEC.md](../privchat-docs/spec/06-ops/DEPLOYMENT_SPEC.md)** - 部署与运维规范
- 历史设计笔记已归档在 `../privchat-docs/_archive/legacy/` 与 `../privchat-docs/_archive/design-iterations/`。

### 实现总结与架构文档
- 认证、黑名单、消息撤回、已读回执、持久化、RPC、文件存储等设计/实现文档请于 **privchat-docs** 或 **privchat/docs** 下查找。

> 💡 **提示**: 设计文档分布在 `privchat-docs/` 与 `privchat/docs/`，以实际仓库结构为准。

## 📄 许可证

本项目使用 Apache-2.0 许可证。详见 [LICENSE](LICENSE) 文件。

## 🤝 贡献

欢迎贡献代码！当前包内尚未提供独立 `CONTRIBUTING.md`，请先按仓库现有提交风格和 issue 约定协作。

## 📞 支持

如有问题或建议，请通过以下方式联系：

- 创建 [GitHub Issue](https://github.com/privchat/privchat/issues)
- 发送邮件至 [zoujiaqing@gmail.com](mailto:zoujiaqing@gmail.com)

---

## 🌟 致谢

感谢所有贡献者和支持者！

### 技术栈致谢
- [Tokio](https://tokio.rs/) - 异步运行时
- [MsgTrans](https://github.com/zoujiaqing/msgtrans) - 高性能网络库
- [sqlx](https://github.com/launchbadge/sqlx) - 数据库访问
- [tracing](https://github.com/tokio-rs/tracing) - 日志和追踪
- [serde](https://serde.rs/) - 序列化框架

---

<div align="center">

**PrivChat Server** - 让聊天更快、更稳定、更安全！ 🚀

[![Build Status](https://img.shields.io/badge/build-passing-brightgreen)]()
[![Test Coverage](https://img.shields.io/badge/coverage-95%25-brightgreen)]()
[![License](https://img.shields.io/badge/license-Apache--2.0-blue)](LICENSE)
[![Rust Version](https://img.shields.io/badge/rust-1.90%2B-orange)]()

**核心功能**: 高覆盖 | **生产就绪**: 进行中 | **测试**: 库单测通过，全量需刷新 | **SDK对齐**: 高


*项目状态：核心库单测通过；FlatBuffers/transfer 重构后的部分集成测试和示例需要刷新*
*已完成功能：消息、群组、好友、@提及、回复、Reaction、在线状态、输入状态、系统通知、文件上传/下载、会话管理、扫码登录、Bot follow、Channel Transfer、Push*
*最新改进：统一 Token API、QR key、server-event、room ticket、多厂商 Push*
*下一步重点：测试刷新、同步/离线 hardening、监控告警、压测、备份恢复*

[快速开始](#-快速开始) • [功能列表](#-功能列表) • [开发文档](../privchat-docs/spec)

</div>
