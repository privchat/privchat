# 单 Region 多 Gate + 多 Msg Raft

适用于隔离环境的 Phase 3 实验部署。仅 privchat-msg 安装 Raft 运行时。单体与未设置 `PRIVCHAT_RAFT_CONFIG` 的拆分版继续走原来的 PostgreSQL 事务。不要在已有生产库上试启动。首次选主会在库中创建区域绑定，之后普通模式拒绝连接该库。

## 启动三副本

1. 准备 Rust 工作区、protoc、PostgreSQL 和 Redis。按 [单区部署](GATE_MSG.md) 完成构建、生成配置和数据库迁移。三台 Msg 使用相同的数据库写入口、Redis、服务配置、Gate 注册表与签发材料。数据库账户首次需有建表权限。数据库主备、对象存储与 Redis 的 HA 由部署方提供。
2. 复制 [raft.example.toml](../raft.example.toml) 给每个节点。各自设置 node_id、独占的持久目录 dir。三个文件的 cluster、region、peers 必须一致。每票使用稳定的正整数 ID。addr 是 msgtrans 共识地址，msg 是 Gate 接入地址。填写可绑定且对端可达的 IP 和端口，示例地址限本机。pin 使用对应节点 gateway.tls 证书的 Base64 SHA-256 SPKI。共识端口只对投票节点开放。
3. 通过密钥管理工具向各 Msg 注入同一份 `PRIVCHAT_RAFT_KEYS` JSON 对象。键为十进制节点 ID 字符串，值为各不相同的 32–128 字节随机字符串。与 `PRIVCHAT_GATE_KEYS` 独立，不发给 Gate。文件目录仅允许服务用户访问，日志包含消息正文。
4. 分别启动各票。以下为第一票，第二、三票对应 9102、9103。首次创建全新组时才设置 BOOTSTRAP，常规启动和故障重启必须去掉该变量。

```sh
export PRIVCHAT_RAFT_CONFIG=raft-1.toml
export PRIVCHAT_MSG_BIND=127.0.0.1:9101
PRIVCHAT_RAFT_BOOTSTRAP=1 target/debug/privchat-msg --config-file config.toml
```

5. 每台 Gate 的 seeds 配置为三个 msg 地址，pins 包含三份公开 pin。Gate 不配置 Region 或 Raft 密钥。沿用原 Gate 启动方式。只有当前 Leader 完成本任期提交、获取 PostgreSQL 单写锁并回放追平后才接受 Gate。切主会断开会话，SDK 重连后使用原幂等键重试并补差。不要启用 Redis multi 模式。

## 提交和恢复

- 单个固定组覆盖全部会话，接受 3、5 或 7 票。节点通过 msgtrans TLS 独立端口传递 Raft 消息。SQLite WAL 以 FULL 同步记录本票的 term、vote、日志、应用位置和会话索引。网络接收回执仅表示进入队列。多数派持久提交并在 Leader 顺序应用后才返回成功。
- 普通发消息在提案前查 PostgreSQL、冻结收件人及业务行并预留事件 ID。附件、改群名和撤回等路径使用未提交事务预演，捕获行后回滚。不同于 Channel PTS，预留的数据库序列号允许跳号。每条提案最大 1 MiB，超大群快照可能超限。
- 回放器从 PostgreSQL 的 `privchat_raft_cursor.persisted + 1` 起读本地已应用日志，按任期锁定游标。消息、PTS、幂等记录、Commit Log、未读变更、投递快照和水位在同一事务提交。SQL 失败保留原日志并重试。任期变更时旧写者无法更新新任期的游标。
- 通过日志中的 committed、applied、persisted 和下列查询核对连续水位。读请求使用 ReadIndex 等待落库，超时返回不可用或断开链路。普通消息按会话及幂等键串行，独立会话共享最多 32 条提案的一批刷盘。涉及多行预演的命令独占写入窗口。下一轮提案等待读屏障覆盖的前缀落库，数据库卡顿会限制吞吐。单个读屏障超时 6 秒，日志所在磁盘剩余不足 512 MiB 时拒绝新写。

```sql
SELECT identity, term, persisted FROM public.privchat_raft_cursor;
```

## 故障处理与边界

失去多数派即停止确认。Unix 上失去领导权的进程重新执行自身并打开原日志，其余平台应由进程管理器重启。原主若被冻结并仍持有 PostgreSQL 单写锁，新主必须等待锁释放。恢复原磁盘后重启原节点，观察落后副本追平。禁止删除游标、清空日志或用空目录替换旧票。磁盘损坏或永久丢票时应停机保全现有副本。当前没有在线换票、快照安装和自动裁剪，日志持续增长，务必监控容量。

本阶段复制消息时间线、关联投递和部分群操作。账户、好友、入退群等业务仍依赖共享 PostgreSQL。仅凭 Raft 日志无法重建整个业务库。持久权限与去重的部分判断依赖 Leader 对已追平数据库的读取。尚未提供独立多组分片、跨 Region 或 PostgreSQL 脱机持续写入。不要将本机故障测试结果当作生产可用性承诺。

## 本机复验

运行前按 [构建与 SDK 测试](GATE_MSG.md) 准备 debug 二进制与 accounts。使用独占测试机。脚本创建临时信任认证数据库与 Redis，进程间均为回环通信。

```sh
cargo test -p privchat-msg
bash scripts/gate-msg-e2e.sh multi --raft
bash scripts/gate-msg-e2e.sh multi --raft --quorum-loss
bash scripts/gate-msg-e2e.sh multi --raft --restart-all --phases phase1,phase2,phase3
bash scripts/gate-msg-e2e.sh multi --raft --acceptance stall
bash scripts/gate-msg-e2e.sh multi --raft --pg-failover --phases phase1,phase2,phase3
bash scripts/gate-msg-e2e.sh multi --raft --acceptance gate
bash scripts/gate-msg-e2e.sh multi --raft --acceptance interrupt
bash scripts/gate-msg-e2e.sh multi --raft --acceptance crash
```

吞吐与阻塞测试推荐在独立目录构建 Release。使用相同故障注入与断言，保留 Debug 版作为功能回归入口。

```sh
cargo build --release --target-dir target/raft -p privchat -p privchat-gate -p privchat-msg --bins
(cd ../privchat-sdk && cargo build --release --target-dir target/raft -p privchat-sdk --example accounts)
bash scripts/gate-msg-e2e.sh multi --raft-release --acceptance burst
bash scripts/gate-msg-e2e.sh multi --raft-release --acceptance load
```

interrupt 暂停投递表写入，核对 SDK 已收到 ACK 后杀死 Leader 并终止未提交事务。crash 额外丢弃发送端下行，重启后核对幂等重试与接收端未读、已读。burst 让首次回放失败一次，核对重试后四个发送者的 400 条提交。

restart-all 在 SDK 已完成写入后同时终止所有 Msg，禁用初始化并从原目录重新选主，核对原记录后再运行 SDK。stall 在两个 Gate 达到连接上限时暂停 Leader 35 秒，随后恢复进程并验证旧主退位。

pg-failover 使用本机 pg_basebackup 与 pg_ctl 创建物理同步备库。脚本停止旧主后提升备库，切换本地数据库入口，核对既有提交并重新发送。实际部署需要外部 PostgreSQL 故障切换和隔离机制。验收结束会核对各投票节点的应用位置及日志内容摘要。

各场景的测试边界和本机样本见[单 Region 验收记录](../reports/regional-raft.md)。
