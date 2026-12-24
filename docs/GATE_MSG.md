# Gate / Msg 单区部署

保留原有单体入口、配置和数据库迁移。拆分部署运行一个权威 Msg 和一个或多个 Gate。客户端协议、登录、READY、投递和补差共用原有处理流程。当前不包含 Raft、多写节点或跨区复制。

## 构建

从同级目录检出 privchat、privchat-protocol 和 msgtrans。必须使用包含 ConnectionInfo 来源信息、before_tls 和 on_upgrade 的配套 msgtrans 代码。Cargo.toml 使用相邻源码路径。以下命令在 privchat 目录执行。

```sh
cargo build --release --workspace
# 也可以单独编译接入节点
cargo build --release -p privchat-gate
```

继续使用单体时，执行原来的 `cargo run` 或 `target/release/privchat --config-file config.toml`。不需要 Gate 密钥、种子节点或任何内部监听器。

## 使用独立进程

按 [快速开始](../README.zh-Hans.md) 准备数据库、Redis、配置、长期证书和服务密钥。迁移和管理子命令仍由 privchat 执行。切换前排空旧入口并停止原单体，保持数据库单实例锁。不要为拆分设置 PRIVCHAT_CLUSTER_MODE=multi。

**Msg 进程**读取原服务端配置。保留 HTTP Service API、数据库、定时任务和投递 outbox，只监听内部 TLS/TCP 消息端口。限制内部监听器只允许 Gate 访问。示例使用回环地址，跨主机部署时改成可达的私网地址。GATE_A_KEY、GATE_B_KEY 由部署方预先独立随机生成并通过密钥管理系统注入。每个密钥至少 32 字节，每个 Gate 使用不同身份。示例假定密钥为十六进制文本。

```sh
export PRIVCHAT_MSG_BIND=127.0.0.1:9100
export PRIVCHAT_GATE_KEYS="$(printf '{"gate-a":"%s","gate-b":"%s"}' "${GATE_A_KEY:?}" "${GATE_B_KEY:?}")"
target/release/privchat-msg --config-file config.toml
```

可选 PRIVCHAT_MSG_ADVERTISE 是逗号分隔的同一 Msg 备用地址。Gate 注册后缓存这些地址，掉线时按顺序尝试并保留配置的种子。Msg 端使用配置中 gateway.tls 的证书及私钥。可用以下命令提取该证书的公开 pin。

```sh
openssl x509 -in certs/server.crt -pubkey -noout |
  openssl pkey -pubin -outform DER |
  openssl dgst -sha256 -binary | openssl base64 -A
```

**Gate 进程**只需自身配置、对客户端提供的证书及对应私钥、Msg 的公开 pin 和自己的注册密钥。不要分发 Msg 私钥或数据库配置。复制 [gate.example.toml](../gate.example.toml) 为 gate.toml，替换 pins、监听地址及证书路径。路径相对进程工作目录，Unix 私钥权限设为 0600。Gate 证书应满足现有 SDK 的 pin 配置。第二个 Gate 使用 gate-b 和对应密钥，同机运行时更换公开端口。

```sh
export PRIVCHAT_GATE_SECRET="${GATE_A_KEY:?}"
target/release/privchat-gate --config-file gate.toml
```

出现 registered at 表示注册成功。公开 TCP 和 QUIC 均使用 TLS，WS 监听路径为 /gate。内部连接用服务端公钥 pin 验证 Msg，Msg 用注册密钥验证 Gate。一个 Gate 当前复用一条活动双向 msgtrans 链路，维护独立的请求和投递并发预算。每个公网连接在 Msg 内映射为唯一虚拟会话，登录成功后携带 Msg 确认的设备绑定。断链后 Gate 关闭关联公网连接，重注册并由 SDK 重连、重认证和补差。结果未知的写入不得自行换新幂等键重试。无法连接 Msg 时不能靠 Gate 继续写入。

## 代理来源

Gate 通过 msgtrans 的 `ConnectionInfo::client_addr()` 获取地址和 `IngressSource`，保留原始 `peer_addr`。PCFH v1 的来源编号只在 PrivChat 中映射。未定义的来源不能转发，也不能降级为直连。

默认直接使用套接字对端地址。可在单体或独立 Gate 进程开启，内部 Msg 端不解析外部代理头。

| 环境变量 | 可选值 |
|---|---|
| PRIVCHAT_TRUSTED_PROXIES | 逗号分隔的可信代理 CIDR，例如 10.0.0.10/32 |
| PRIVCHAT_TCP_PROXY | direct、proxy_v1、proxy_v2、proxy_v1_or_v2。在 TLS 前读取必需的 PROXY 前缀 |
| PRIVCHAT_WS_PROXY | direct、x-forwarded-for、x-real-ip、forwarded。在 Upgrade 时提取单个指定头 |

启用后对应监听器必须只允许可信代理访问。代理须覆盖不可信来源或追加观察到的上一跳。多个地址从右向左解析，来源缺失或无效时拒绝接入。QUIC 只支持直连。内部 PCFH 头由 Gate 构造，外部扩展不会被当作可信身份。

## 本地验收

使用带 initdb、postgres、psql、redis-server、openssl、Python 3 的普通非 root 用户。脚本创建临时回环服务，不使用项目现有数据库。需要同级 privchat-sdk 仓库。

```sh
cargo build --workspace
(cd ../privchat-sdk && cargo build -p privchat-sdk --example accounts)
bash scripts/gate-msg-e2e.sh monolith
bash scripts/gate-msg-e2e.sh multi
bash scripts/gate-msg-e2e.sh multi --transport websocket --proxy xff
bash scripts/gate-msg-e2e.sh multi --transport tcp --proxy v2 --restart
bash scripts/gate-msg-e2e.sh monolith --transport tcp --proxy v1 --db-tests
bash scripts/gate-msg-e2e.sh multi --transport quic
```

TCP / WS 拆分用例按连接在两台 Gate 间轮转。QUIC 测试直连第一台 Gate。代理用例使用测试转发器构造真实前缀或 HTTP 头并检查登录审计表。restart 在 SDK 登录前重启 Msg，验证重新注册。脚本未覆盖生产负载、长时间网络隔离或无损切换。
