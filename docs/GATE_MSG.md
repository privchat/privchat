# 单 Region 四服务部署

单体沿用 `privchat`，在进程内装配四角色。分布式部署只交付完整的 Gate、Msg、Logic、File 组合。

| 交付目标 | 部署与验收 |
|---|---|
| 单体版本 | 一个进程，保留现有客户端协议、配置、数据库迁移和 CLI |
| 四服务分布式测试版本 | 多 Gate、单 Msg、单 Logic、多 File，单 Region 无 Raft |
| 单 Region Raft 生产版本 | 多 Gate、默认三个 Msg 投票节点、冗余 Logic、多 File、PostgreSQL HA。仍须完成联合长稳与数据库隔离验收 |
| 多 Region | 暂未启动 |

以下命令使用 Phase 3 冻结产物和隔离测试库，先按 [Raft 验收说明](REGIONAL_RAFT.md) 设置 `PRIVCHAT_CAPACITY_BUILD`。两条命令分别测试无 Raft 的四服务联调、区域 Raft 的切主与恢复。故障注入只用于隔离环境。

```sh
PRIVCHAT_TEST_GATE_CATALOG=1 bash scripts/gate-msg-e2e.sh split
PRIVCHAT_TEST_GATE_CATALOG=1 bash scripts/gate-msg-e2e.sh regional --raft-release --raft-groups 2 --acceptance crash --pg-failover --pool --routed-ingress
```

仅运行 Gate 和 Msg 的 `multi` 链路夹具用于定位问题，不能作为独立部署版本验收。下文的单 Msg 描述四服务测试环境中的消息角色。现有实现仍有部分业务依赖 Msg 直接访问 PostgreSQL，迁移状态见[拆分记录](../reports/embedded-roles.md)。

## 单区 Msg 启动与装配

单 Msg 和单 Region Raft 使用同一个 Msg 库启动入口。命令行负责读取配置、初始化日志
和启动目录会话，目录会话覆盖整个服务生命周期。内核消费已经验证的部署模式，
决定何时创建业务实例、绑定哪种 Gate 监听器，以及是否需要投影恢复屏障。

- 单 Msg 使用独立模式配置注入历史读取、登录写入、消息写入、频道与管理读服务，
  不安装区域权威，不启动投影工作组，不发布副本端点，服务任期为零。
- Raft 只在投票程序发出已提交的领导任期后安装一次区域权威。创建业务实例前
  先安装同一权威，监听器和应用共用其路由视图。跟随者不创建业务实例。
  Msg 选择本地或远程投影，完成恢复后才把本任期的端点和转发凭据交给入口。
  失去任期时继续退出并以原参数重开投票节点，禁止再带引导集群开关。
- `privchat-internal` 定义进程内的配置和应用接口，接口不持有数据库连接或 Raft 节点。
  目前由根包实现业务装配。正式启动不编译原二进制的 region 测试模块。
  分区测试仍使用相同启动源文件和带故障点的测试投票程序。
- 内嵌 Logic 负责按数据库实际类型核对系统发送者、账号创建查重与插入。
  普通账号使用数据库默认 ID，指定 ID 的账号保留原值。一次查重按 ID、用户名、
  邮箱顺序返回首个冲突，最终以唯一约束为准。只重试二维码键碰撞。
  Msg 仍负责账号顺序和提交屏障，Logic 使用调用方事务，不独立提交。
  单体使用内嵌 Logic。启用系统消息的独立 Msg 和完成回放的区域协调者在开放 Gate 前，
  通过账号通道调用 Logic 核对系统发送者的原始类型，缺失时按指定 ID 创建。
  类型冲突、远端失败或租约超时均终止启动，不覆盖冲突账号。
  目录中的写者租约可能早于 Gate 监听就绪，接入仍需完成 Gate 握手。
  强杀后的旧租约最多保留一个 TTL，启动等待预算为 TTL 加两次续约间隔（当前 50 秒）。
  Msg 的其他数据库访问仍需单独迁移，尚不能撤销全部数据库权限。
- 推送偏好的请求校验和响应编码由 Logic 库提供。RPC 适配层只从已认证会话取用户 ID。
  更新时省略字段保持原值，显式 `false` 会写入，空补丁拒绝。经账号通道调用 Logic（137–139）。单 Msg 在写者事务内按字段合并，
  区域协调者提交 Logic 回滚预演后返回的完整偏好和版本。推送前通过 140 读取
  预览、全局静音、会话免打扰和未读总数的同一快照，查询失败时停止本次推送。
  141 只返回设备是否全部开启推送。Logic 写者需要用户设置的查询、插入和更新权限，
  以及设备推送开关与会话未读、免打扰的查询权限，列授权见 `scripts/directory_fixture.py`。
- 设备明细、令牌登记与失效、推送开关、注销及连接标志复用账号通道（142–145）。
  单 Msg 写入和区域临时连接更新必须通过当前写者校验。区域预演回滚后由 Msg
  提交带设备版本的持久变更。设备在线状态不写入回放记录。失效回执必须匹配当前令牌。
  Logic 写者还需要认证设备的平台读取、推送设备列读写、注销删除及 ID 序列使用权限。
  诊断日志禁止打印推送请求体。
- 已投影的完整消息、去重索引、频道归属和历史分页使用 Logic 方法 146。
  客户端重试仍可走轻量回执。完整去重查询与写事务冲突处理共用索引校验。
  已有索引找不到消息、关联字段不一致或分区匹配不唯一时返回错误，禁止按新消息重发。
  Msg 仍负责权限、顺序及未投影窗口，远端查询失败不允许回退到本地数据库。
- 验收包括关闭默认特性的 Msg 库、四服务独立启动、直连和路由切主。
  配置、日志、指标名称、目录租约及单体入口不变，回退无需迁移数据。

## 单区消息未读角标

- 单 Msg 和单体由 Logic 在消息事务内复用投递接收者的 INSERT RETURNING 集合，
  按用户 ID 升序写入 PostgreSQL 角标。普通消息排除发送者，系统消息、反应和撤回
  事件不增加角标。重复收件人只计一次。无接收者、写入失败和晚到的幂等冲突
  必须回滚本次消息、PTS、投递和角标变更。不得在提交后重新查成员来补写数据库。
- 撤回与扣减同事务，仅扣减原消息尚未读且非发送者的角标，跳过系统消息，
  最低为零。区域 Raft 的加减仍由已提交事件投影一次，预演不写角标。
- 单 Msg 已读推进先锁定频道 PTS，再以新语句读取游标与角标，避免等待锁之前的
  旧快照。部分已读只保留该用户实际收到且未撤回的后缀，旧游标重试不修改角标。
  同一事务提交游标与角标后才更新内存；缓存失效不能撤销已提交结果。
  所有模式的 `message/status/count` 由 Logic 读取持久角标，查询失败返回错误。
- 提交后的 Redis 和本地缓存只加速读取。每批最多 256 个用户，超时后不重试
  结果不确定的增量。服务端群发按同一上限分段更新内存索引，段间释放写锁。
- 升级前给独立 Logic 的消息写入角色补充以下列权限（角色名按部署替换），
  暂停写入并排空旧版角标队列，核对已读游标和角标后一起替换 Msg 与 Logic。
  禁止混跑新旧写者。回退同样停写排空并整套切换。客户端协议和 WAL 不变。

```sql
GRANT SELECT(unread_count,updated_at), UPDATE(unread_count,updated_at)
    ON privchat_user_channels TO message_writer;
GRANT UPDATE(revoked,revoked_at,revoked_by,updated_at) ON privchat_messages TO message_writer;
GRANT SELECT,INSERT,UPDATE(channel_id,status,followed_at,unfollowed_at,updated_at) ON privchat_bot_follow TO message_writer;
GRANT USAGE ON SEQUENCE privchat_bot_follow_id_seq TO message_writer;
GRANT INSERT(direct_user1_id,direct_user2_id,create_source,create_source_id) ON privchat_channels TO message_writer;
GRANT INSERT(user_id,username,password_hash,phone,email,display_name,avatar_url,user_type,status,privacy_settings,created_at,updated_at,last_active_at,business_system_id,qr_key) ON privchat_users TO message_writer;
GRANT USAGE ON SEQUENCE privchat_users_user_id_seq TO message_writer;
GRANT SELECT(user_id,user_type,status,phone,created_at,last_active_at,business_system_id),UPDATE(username,email,phone,status,last_active_at) ON privchat_users TO message_writer;
GRANT SELECT(username,email,password_hash) ON privchat_users TO message_writer;
GRANT SELECT(display_name,avatar_url,updated_at,sync_version),UPDATE(display_name,avatar_url,updated_at) ON privchat_users TO message_writer;
GRANT SELECT(privacy_settings),UPDATE(privacy_settings) ON privchat_users TO message_writer;
GRANT SELECT(key,value,updated_at),INSERT,UPDATE(value,updated_at) ON privchat_platform_settings TO message_writer;
GRANT SELECT,INSERT,UPDATE,DELETE ON privchat_message_reactions TO message_writer;
GRANT SELECT(channel_id,user_id,last_read_pts) ON privchat_channel_read_cursor TO message_writer;
GRANT SELECT(channel_id,user_id,joined_pts,left_pts) ON privchat_channel_membership_interval TO message_writer;
```

### Bot 关注与个人资料

四服务单 Msg 需在同一组 Logic 上配置频道读写与消息写者，并同时启用
`PRIVCHAT_REMOTE_CHANNELS=1` 和 `PRIVCHAT_REMOTE_MESSAGE_COMMIT=1`。
Bot 关注在单个事务内创建或修复私聊并更新关注关系，账号搜索和详情读取相同主库。
取消关注保留私聊。个人资料仅允许本人改昵称、头像，字段缺省保持原值，空白清空。
Logic 错误不回退到 Msg 本地数据库。

单 Region 启用前必须统一更新支持 `BotFollow` 的投票节点、Logic 投影器和恢复工具。
关注记录与私聊按频道分区投影，资料更新沿用分区 0 的 `Account` 增量。
两者均不分配聊天 PTS。客户端 RPC 保持原有请求和响应结构。

### 隐私设置与用户名搜索

四服务单 Msg 同时开启 `PRIVCHAT_REMOTE_CHANNELS=1` 和
`PRIVCHAT_REMOTE_MESSAGE_COMMIT=1`。Logic 使用消息写者连接处理个人隐私和平台开关，
账号搜索使用频道连接。两个连接指向同一个 PostgreSQL 主库。只配置远程频道而缺少
消息写者时，隐私命令返回不可用，禁止通过 Msg 本地库绕过租约。
平台配置缺行时默认允许用户名搜索，值必须是 JSON 布尔值。损坏的值阻止用户名命中，
管理读取报错，修正后立即生效。

单 Region 的平台开关新增 `PlatformSearch` WAL 记录。启用管理写入前统一更新所有
Msg 投票节点、Logic 投影器和恢复工具。旧版无法解码包含此记录的日志。该记录与
账号变更共用分区 0，投影完成后管理请求才返回，不分配频道 PTS。


验收覆盖并发重复发送、接收者去重、写入失败回滚、撤回、独立 Logic 限权写入，
以及区域双组切主后的未读与游标核对。独立压测须复核大群事务持锁和发送 P99。

## 单区历史未读和提交后投递

- 部分已读和撤回使用同一接收资格。投递快照尚在时以原事件的收件人记录为准，
  不能用当前成员覆盖。投递记录或 Commit Log 已清理时按 PostgreSQL 消息行定位原 PTS，
  Direct 使用固定双方，群和其他频道使用历史成员区间
  `joined_pts < pts AND (left_pts IS NULL OR left_pts >= pts)`，重复区间只计一次。
  已读上限为现存角标，撤回不扣发送者、已读者和原先无资格的成员。
  升级前核对旧群的成员区间，缺历史不能用当前成员名单回填。
- Logic 负责 PostgreSQL 投递认领、逐人租约校验、回写、过期处理、父任务收敛、
  保留期清理和死信恢复审计。Msg 注入实例标识和租约令牌，负责限流、编码、路由、
  在线回执、离线入队和指标。先通过内嵌接口交接，远程接口未验收前保留现有连接池。
- 先按事件、用户排序并按收件人限量认领，再按事件合并返回。每个事件只传一份
  正文、规范事件和消息元数据。不同收件人的尝试次数、租约和结果不可合并。
  每批每个事件只构造一次推送，在线路由借用同一对象，离线按事件成批入队。
  单条解码失败只影响该事件。兼容逐人认领接口保留，重试次数和等待窗口不变。
- 验收覆盖保留期前后、退群重入、撤回、混合尝试次数、过期重领、并发完成和
  单体与四服务群发对账。新增消息写入角色在启动时检查角标读写列权限。
  本次不修改消息协议、数据库结构或 WAL。回退需排空投递并核对未读。

## 单区 Gate 连接的运行边界

`privchat-msg` 库负责面向 Gate 的内部 msgtrans TLS 监听器、挑战及注册、双连接槽、
租约、拓扑快照、虚拟会话号、路由纠正与有界断线清理。Raft 模式直接使用当选节点的
同一份路由权威，单 Msg 不提供 Raft 路由。监听器依旧在协调者恢复屏障之后才启动。
`privchat-internal` 只定义会话回调、路由校验与监听器装配接口，不持有业务状态。

过渡期由 Msg 程序向 ChatServer 注入监听器，后者提供现有会话处理器。Rust 调用方在
`run_msg*` 前通过 `with_msg_listener` 绑定实例；缺失时在启动监听之前拒绝运行。
单体 `run` 继续直接接收客户端连接。命令行用法、端口、证书、metadata 和帧格式不变。
首次认证和应用层权限检查仍在业务处理器执行，传入的虚拟会话绑定必须与当前设备会话相符。

反向投递只取得可取消的路由快照，不跨网络等待持有映射锁。写前和收到回执后都校验
Gate 身份、连接代次、租约和原始会话号。断线时先撤销路由，再回收应用会话。
验收覆盖无根包的连接生命周期测试、单体与多 Gate、直连与路由切主、过期回执及排空。
反向投递的内部接口由 `privchat-internal` 提供，单体绑定本地 transport，拆分部署由
Msg 监听器绑定 transport 和路由表并交给应用。应用只调用发送、请求和关闭接口，不组装
Gate 控制帧。每次向同一用户的多个设备推送时只编码一次，设备任务共享不可变字节，
独立计算回执与超时。每条内部帧仍按原格式写入操作码、会话号、业务类型和正文。
发送和断开前只短暂读取投递句柄，等待网络时不得占用句柄读锁。路由中的原始来源
按连接共享，只对当前包核验设备绑定和 QUIC 直连地址变化，不修改注册时的来源。
验证多设备共享正文、迟到回执、连接替换、QUIC 地址变化和非直连地址伪造拒绝。

回退时同时回退 Msg 库、应用适配器和内部接口，无数据库迁移。

## 拆分包初始化

拆分包只交付 Gate、Msg、Logic、File 四个程序。首次部署在空的受控目录执行
`privchat-msg generate-config config.toml` 生成 Msg 基础配置和本机测试 TLS 材料。
该命令与单体共用生成逻辑，在读取运行时配置、连接 Logic、启动监听和打开 WAL 之前退出。
它会重新生成配置中的密钥，不能用于覆盖在用配置。已存在的 TLS 材料保留。
生产部署应单独配置正式证书、服务身份和各角色凭据，不能把整份配置分发给所有节点。

迁移由 `privchat-logic migrate` 配合迁移账户的 `DATABASE_URL` 执行。Msg 不执行迁移。
单体仍使用 `privchat generate-config config.toml` 和 `privchat migrate`。
拆分验收的初始化和恢复阶段不得调用单体程序。验收辅助工具与 SDK 不属于交付包。

## Phase 3 在线状态持久化契约

单体保留进程内 Logic。单 Msg 配置独立 Logic 的频道写入服务后使用该连接，
单 Region Raft 启用远程业务规划后使用规划连接。两者均由 Msg 发起
msgtrans 请求，沿用 mTLS、Msg 实例租约、现有服务发现与 metadata 中的 traceId。
未启用相应远程服务的兼容部署继续进程内调用。启用后禁止在远程失败时回退到 Msg 直连写库。

- 内部业务请求类型 76 代表单 Msg，77 代表单 Region 协调者。请求、应答各限 64 KiB，
  使用固定宽度大端二进制编码，拒绝多余字节。响应绑定原请求，不能混用批次或用户。
- Logic 按用户批量读取或写入最后活动时间，每批最多 1000 人。时间单位是 Unix 秒，
  按用户只保留最大时间。写入和过期清理复用业务写事务，在提交前再次校验活跃租约和
  PostgreSQL 写者标记。协调者还须匹配已恢复任期。过期清理每批最多 10000 行，
  保留期至少 30 天。活动时间是可合并的观测值，不计入聊天 PTS 或 Raft 消息日志。
- 可见性一次最多检查 100 个目标，只有双向任一直聊关系可以授权其他用户。
  发布目标按 channel_id 递增分页，每页最多 1000 个。失败不能授予可见性或发布半页结果。
  活动历史不能恢复在线连接。在线状态仍由 Msg 的有效会话决定。
- 周期刷新只在确认成功后移除同一时间的待写项。失败保留待写数据，下一次刷新可安全重试。
  过期清理失败不绕过租约。部署时先更新 Logic 和数据库权限，再启用对应 Msg。

## 通过 Logic 目录发现 Raft 跟随节点入口

单 Region 的应用层路由可让两台 Gate 各自维持到两个不同跟随节点的 msgtrans 连接。Gate 不参与 Raft。每个入口仍向当前协调者注册并转发请求，业务写权限、租约和投影检查保持不变。以下配置需要同一版本的 Gate 和 Msg，原有直连目录配置无需变更。

1. 在每个 Raft peer 上设置 `ingress` 和 `routed = true`，保留独立的 `msg` 地址。入口的 TLS 证书须匹配 Gate 信任的证书指纹。在每台 Msg 上设置 `PRIVCHAT_DIRECTORY_ROUTED=1` 和 `PRIVCHAT_DIRECTORY_CLIENT`。
2. 所有 Logic 实例使用相同的 mTLS 身份映射。每个 Msg 的登记地址填写该节点的 `ingress`，能力掩码填写 `17`。协调者完成追平并开放业务后发布就绪值 `1`。本地路由监听已启动、已知当前协调者、自己和协调者均为投票成员的跟随节点发布 `16`。它不能凭此就绪值调用要求业务就绪的 Logic 接口。选举中或无有效 Leader 时撤销跟随入口就绪值。
3. Gate 设置 `PRIVCHAT_DIRECTORY_CLIENT`，在 TOML 中使用 `directory_routed = true`、`pool_size = 2`、`seeds = []`，省略 `discovery_dir`。Gate 只从有效目录租约中选择跟随入口。失去一条连接时，另一条可继续服务，恢复的槽位避开仍在线的端点。已绑定到失效连接的会话需要重连。

回退时同步恢复 Logic 中的 Msg 直连地址和能力值 `1`，移除 Msg 的 `PRIVCHAT_DIRECTORY_ROUTED` 与 Gate 的 `directory_routed`，并将直连池恢复到单槽。更换目录身份映射前先排空旧连接，避免新旧地址同时生效。

## 独立 Logic 和 File

四服务构建后还需按[注册与独立服务配置](../reports/embedded-roles.md)配置服务身份、监听地址和调用方。独立 File 使用 `privchat-file --proxy --config-file file.json`，多节点各自注册，保留已有上传会话的归属。

整包和分片 RPC 在秒传查询之前调用 `privchat_file::admission`，检查明文大小、文件名（最多 255 字节）和摘要格式。超限返回 `FileTooLarge`。
`privchat_file::plan` 在查重前根据当前密钥 ID 和明文长度确定附件格式、分块大小与密文总长度。新建整包私有会话和分片会话时，File 库用同一组参数生成会话与签发响应。独立 File 收到 Open 后，在占用上传 ID 或创建 S3 分片上传前，按协议重新计算密文长度，拒绝格式版本、分块大小或总长度不合法的请求。

整包和分片申请共用 [File 准入契约](https://github.com/zoujiaqing/privchat-docs/blob/2f789b110f9fae1e5e27b70b5a6dcddcbea547aa/spec/02-server/FILE_SERVER_SPEC.md)。`privchat_file::preflight` 在查重前校验请求与传输能力，冻结加密参数。`UploadAdmission` 不含用户和密钥材料。Logic 使用认证会话中的用户签发凭证或生成 `UploadReservation`，File 使用预留信息创建会话。两种结构只在进程内传递。拆分部署仍经 Msg 接收申请，独立 File 负责实际上传。

分片与独立完成整包共用一次 Logic 查重与预留请求。命中只返回认领路径，未命中或强制分片上传才消耗文件 ID。操作 6 替换独立发号操作 2，Msg 与 Logic 需同步更新。请求失败时关闭本次签发，禁止本地补发 ID。网络重试可能留下未使用的序列值。

上传回调由 Logic 选择发布凭证、认领记录或整包会话核验路径。File 仅在验证通过后尝试清理本地分片会话。认领遇到凭证存储故障返回可重试错误，已成功的认领仍可按原凭证重放。独立 File 的回调无需 Msg 挂载上传卷。

上传凭证签发、校验和秒传认领规则归属 `privchat_logic::file_upload`。签名凭证只走签名校验，UUID 凭证通过宿主注入的共享存储读取。认领先按当前用户和凭证摘要查询已完成结果，未命中才校验新建权限、用途、用户和内容摘要。两步共用同一元数据服务和 traceId。查重、分配文件 ID 和认领记录由 Logic 的元数据接口处理。

根包仍装配 RPC、密钥配置与 Redis 连接，并编排查重、文件 ID 申请和非私有整包签发。当前 RPC 入口在本进程调用 Logic 库，拆分模式的元数据操作经已有内部通道发给独立 Logic。Gate 路由没有变化。

### 独立 File 作为私有下载源站

默认保留已有外部 HTTPS 源站。使用私有卷的 Unix File 可选择自己提供密文下载。先部署 File，再切换签发方。

1. 每个节点的 `completion` 增加 `"download_key": "/run/secrets/file-download.key"`。文件仅服务账号可读，内容为独立随机 32 字节的无填充 Base64URL 编码。每个卷单独配置，禁止复用附件密钥。当前节点的 `base_urls` 项使用 `https://media-1.example.org/files` 这样的地址。
2. 在 TLS 入口把对应域名的 `/files/` 原样转给该节点的 File HTTP 监听端口，保留查询参数和 Range。访问日志去除查询串。禁止把同一目录作为匿名静态资源暴露。后端仅挂载自己的卷，保持密钥和上传临时区私有。
3. 在 `PRIVCHAT_FILE_OPENER` 指向的 JSON 中，将这些 `file_node` 源 ID 加入 `"remote_read_sources": [16, 17]`。使用独立完成模式，每个 ID 对应一个 File，来源配置的 HTTPS 基址必须与节点一致。每个源只覆盖本节点发布的标准密文路径。迁移存量数据前先核对路径和归属。
4. 客户端通过 `file/get_url` 获取有效期 15 分钟的下载地址。完成上传返回的路径本身不授予下载权限。支持 GET、HEAD 和单段 Range。授权或签发失败时返回错误。切换密钥后旧链接失效，需要重新申请。已签地址在过期前可重复使用，权限撤销会阻止再次签发。

启用 `independent_completion=true` 和 `remote_grants=true` 时，可直接使用一个已登记的 `file_node` 作为默认源。每个上传节点使用不同的源 ID，所有 `file_node` 与 S3 源均须列入 `remote_read_sources`，每个 ID 只列一次。Msg 不需要挂载文件卷，不得携带存储密钥或配置内嵌直传。保留的 local 源在该模式下不可读写，上线前须迁移其历史引用。签名不可用时请求失败。回退须整体切换配置，不能单独移除签名源。

单 Msg 仍在本地处理投影和审核。只有已注册的 Raft Msg 可以配置 `PRIVCHAT_PROJECTION_SEEDS` 启用远程投影，或设置 `PRIVCHAT_REMOTE_MODERATION=1` 或 `plan` 启用远程审核。即使两项均启用，Msg 仍需要 PostgreSQL 连接和写入者锁。请保留 Msg 的数据库配置。

### 单 Msg 会话业务

已注册的单 Msg 可将普通私聊创建与修复、用户资料、好友关系、频道、群组及群成员同步分页、隐藏、置顶和免打扰写入交给独立 Logic。先为同一 PostgreSQL 主库上的专用角色授权。以下示例假定角色已有数据库连接权限及 public 模式使用权限。

好友分页与关联用户分页使用同一个 Logic 读服务。升级时先补齐下表中用户联系方式、好友关系和机器人关注字段的读取权限，再更新 Logic 和 Msg。好友关系和对端资料在同一条 PostgreSQL 语句中读取，分页沿用关系版本，嵌入的资料使用用户版本。查询失败时重试原游标，禁止退回 Msg 本地查询。

`account/user/detail` 使用同一条 msgtrans 连接上的内部操作 37。Logic 先确认目标是否可见及好友关系，Msg 按请求来源执行访问策略，Logic 再核对关系并返回同一快照的资料、版本和关注状态。关系变化时重新发起完整请求。联系方式仅在本人查看时返回，访问探测不传资料，按查看者裁剪的结果不得写入全局资料缓存。请仅将上述查询权限授予 Logic 专用数据库角色。Msg 仍负责来源校验、组合添加好友权限和签发查看凭证。

`account/search/query` 通过内部操作 38 交给 Logic。用户名、用户 ID、手机号、邮箱依次精确匹配。先选中最高优先级的命中项，再判断个人隐私和助理可见性，禁止隐藏命中后继续寻找另一位用户。平台关闭用户名搜索时跳过第一项。用户 ID 命中沿用账号搜索权限，但不解锁用户名。关键词去除首尾空白后限 1 到 1024 个 UTF-8 字节，不允许 NUL。Msg 保留搜索会话签发。搜索条件可能包含联系方式，生产环境应禁用 SQL 参数日志。

详情和搜索在各自的 PostgreSQL 语句内读取双向黑名单和非好友消息权限，仅返回能力判断。好友申请携带查看凭证时仍须检查当前黑名单，查询失败时拒绝写入。单 Msg 的好友和拉黑操作对排序后的用户对持有事务级锁，等待锁最多三秒。Raft 模式沿用区域写入顺序。两种模式都在创建申请的事务内重新检查黑名单。升级需补齐下面的字段授权并同步更新 Msg 和 Logic。

好友申请、通过、拒绝、撤回、备注、删除和黑名单增删共用 Logic 的双人关系命令。远程单 Msg 通过内部操作 40 使用当前写入租约直接提交事务。区域 Raft 通过操作 39 请求 Logic 生成变更，预演事务回滚后由 Msg 校验命令、模式、关系方向和状态，再提交 Raft 并等待投影。相同状态的重复投影不再递增版本。远程写入失败禁止回退到 Msg 直写。内嵌单 Msg 的双人锁等待上限为三秒，远程写入和区域预演使用 200 毫秒锁等待预算。

内部操作 41 查询双人关系。请求按调用者、对端顺序携带两个正整数用户 ID 和部署模式。Logic 校验 Msg 租约，单 Msg 使用渠道写入连接，区域 Raft 使用规划连接。单条 PostgreSQL 查询同时读取主动拉黑、被拉黑、好友、删除记录和对端待处理申请。响应依次回显两个大端 64 位 ID，最后一个字节的低五位按上述顺序表示结果，高三位必须为零。Msg 拒绝方向不符、长度异常和租约已变化的响应。私聊发送先检查对端拉黑，再检查本人拉黑，然后判断助理、好友、删除记录和陌生人隐私限制。查询失败返回策略不可用，禁止降级到本地查询。此操作合并关系判定，不覆盖用户类型或隐私配置查询。

内部操作 42 读取好友 ID、单条好友关系、收到或发出的待处理申请、黑名单列表、单条拉黑记录和黑名单数量。单 Msg 与区域 Raft 沿用操作 41 的连接选择。升级前给单 Msg 的 Logic 角色补齐黑名单创建时间的读取权限。按时间倒序返回的列表用对端 ID 升序打破平局。Msg 校验查询回显、用户范围、读租约和结果类型，失败不回退到本地 SQL。

旧接口仍返回完整列表。内部每个响应最多携带 960 KiB 的结果数据，超过时 Logic 每次重新查询和序列化列表，携带完整长度和 SHA-256 摘要，按字节偏移返回对应片段。Msg 在最后一片验证完整内容，拒绝跨版本拼接、错序和截断。此路径不跨请求持有数据库连接，代价是超大列表会重复查询并占用与完整结果成比例的内存。增量同步继续使用已有的实体分页接口。

```sql
GRANT SELECT,INSERT,UPDATE,DELETE ON privchat_user_last_seen TO channel_writer;
GRANT SELECT(user_id,username,display_name,avatar_url,user_type,status,updated_at,sync_version,phone,email,privacy_settings) ON privchat_users TO channel_writer;
GRANT SELECT(key,value) ON privchat_platform_settings TO channel_writer;
GRANT USAGE ON SEQUENCE privchat_friend_sync_version_seq TO channel_writer;
GRANT INSERT(user_id,friend_id,status,source,source_id,request_message,created_at,updated_at), UPDATE(status,source,source_id,request_message,updated_at,alias) ON privchat_friendships TO channel_writer;
GRANT INSERT(user_id,blocked_user_id,reason,created_at), UPDATE(reason), DELETE ON privchat_blacklist TO channel_writer;
GRANT SELECT(user_id,blocked_user_id,reason,created_at) ON privchat_blacklist TO channel_writer;
GRANT SELECT(user_id,bot_user_id,status) ON privchat_bot_follow TO channel_writer;
GRANT SELECT(user_id,friend_id,status,alias,request_message,source,source_id,created_at,updated_at,sync_version) ON privchat_friendships TO channel_writer;
GRANT SELECT(create_source,create_source_id) ON privchat_channels TO channel_writer;
GRANT SELECT(last_message_id,message_count,created_at,updated_at) ON privchat_channels TO channel_writer;
GRANT INSERT(channel_id,channel_type,direct_user1_id,direct_user2_id,create_source,create_source_id,created_at,updated_at,sync_version) ON privchat_channels TO channel_writer;
GRANT INSERT(channel_id,user_id,role,joined_at) ON privchat_channel_participants TO channel_writer;
GRANT INSERT(unread_count) ON privchat_user_channels TO channel_writer;
GRANT USAGE ON SEQUENCE privchat_channels_channel_id_seq TO channel_writer;
GRANT SELECT(channel_id,channel_type,direct_user1_id,direct_user2_id,group_id,last_message_at,sync_version) ON privchat_channels TO channel_writer;
GRANT UPDATE(allow_search,join_policy,allow_member_invite,allow_member_add_friend,all_muted,allow_member_post,forbid_forward,description,settings,max_members,updated_at) ON privchat_groups TO channel_writer;
GRANT USAGE ON SEQUENCE privchat_group_sync_version_seq TO channel_writer;
GRANT SELECT(group_id,status,name,description,avatar_url,owner_id,member_count,created_at,updated_at,sync_version,allow_search,join_policy,allow_member_invite,allow_member_add_friend,all_muted,allow_member_post,forbid_forward,max_members,settings) ON privchat_groups TO channel_writer;
GRANT SELECT(group_id,user_id,role,nickname,mute_until,joined_at,left_at,updated_at,sync_version,permissions),UPDATE(updated_at) ON privchat_group_members TO channel_writer;
GRANT SELECT(channel_id,user_id,left_at,nickname,permissions,mute_until,joined_at) ON privchat_channel_participants TO channel_writer;
GRANT SELECT(channel_id,user_id,is_pinned,is_muted,is_hidden,unread_count,updated_at,sync_version),
      INSERT(channel_id,user_id,is_pinned,is_muted,is_hidden,updated_at,sync_version),
      UPDATE(is_pinned,is_muted,is_hidden,updated_at,sync_version) ON privchat_user_channels TO channel_writer;
GRANT USAGE ON SEQUENCE privchat_channel_entity_sync_version_seq TO channel_writer;
GRANT SELECT ON privchat_service_directory,privchat_service_slots,privchat_service_registrations TO channel_writer;
GRANT UPDATE(revision) ON privchat_service_directory TO channel_writer;
GRANT UPDATE(ready) ON privchat_service_slots TO channel_writer;
```

所有 Logic 以 `--reads` 启动，配置 `PRIVCHAT_MODERATION_DATABASE_URL` 和专用的 `PRIVCHAT_CHANNEL_DATABASE_URL`。Logic 就绪后，在已注册的单 Msg 上设置 `PRIVCHAT_REMOTE_CHANNELS=1` 并重启。该开关独立于管理查询和登录审计，无需开启 Raft。未设置时沿用进程内 Logic。Msg 仍负责其他业务数据库操作，保留原有权限。

开启后，单 Msg 通过 msgtrans 操作 12 按频道 ID 分页读取成员索引，每页最多 256 条，操作 11 读取频道快照，每次列表请求最多并发读取 4 个快照。升级前先按上方授权补齐群策略、参与者、用户和好友字段，再重启 Logic 进行权限预检。

用户资料同步使用操作 34 的第 4 类分页。Logic 在一个 PostgreSQL 查询中筛选本人、有效好友、私聊对象和仍在同一群的用户。指定用户范围时只查询本人和目标用户。用户名只下发给本人。无权查看的私人助理行只推进版本，不传输资料。每页最多 200 行，额外查询一行判断是否还有数据。好友表不可用时返回错误，客户端保留原游标重试。

Raft 模式先经过读取屏障，再由 Logic 的规划连接查询资料。升级时先向该连接补齐上面所列的用户、好友和频道读取权限，升级所有 Logic 后再升级 Msg。单 Msg 启用远程频道读写后使用 `channel_writer`，未启用时使用内嵌 Logic。用户资料分页无需读取密码、手机号、邮箱或隐私设置。好友实体保留独立的同步接口。

实体同步分页走 msgtrans 操作 34。设置写入走操作 35，与 Raft 规划操作 33 分离。操作 35 在 PostgreSQL 提交后回显频道、用户及操作码。相同值的重试不会更新已有记录的同步版本。写入事务检查当前 Msg 持有的单写者锁、进程标识和目录租约。远程失败向客户端返回错误，禁止改用本地写入。响应丢失时客户端可以按目标值重试。

私聊打开使用操作 36。请求包含规范排序的两个用户 ID、来源及来源 ID。Logic 在单写者事务中获取用户对的事务锁，按无序用户对查找已有频道。新建时，频道、两条参与者记录和双方的用户会话必须一次提交。已有频道缺少一侧或两侧用户会话时仅补缺行，保留已有设置、未读数和频道 ID。重复打开返回 `created=false`。该操作不处理私人助理的专用绑定流程。服务端可能在提交完成后丢失响应，调用方可按同一用户对重试。先补齐上述列和序列权限、升级全部 Logic，再更新 Msg。低版本 Logic 不提供操作 36。

普通用户主动打开已有私聊时，RPC 在确认频道身份后单独恢复调用方的可见性。单 Msg 使用操作 35，Raft 使用偏好规划和投影。两步独立提交，恢复失败会返回 RPC 错误，已提交的频道和缺行修复仍然有效，可按相同用户对重试。判断依据是持久化的隐藏状态。已可见时不分配新的同步版本，不写新的偏好日志。对方的设置、后台创建或修复、私人助理专用绑定均不触发自动恢复。

回退时先在 Msg 关闭开关并重启，再撤销 Logic 的会话连接池。切换到 Raft 前停止单 Msg 写入并关闭该连接池。Raft 规划和单机会话写入不能共用同一 Logic 实例，数据库已有 Raft 元数据时禁止启动单机会话写入。

### 单 Msg 的私聊频道、系统发送者和管理消息查询

已注册的单 Msg 可单独启用远程管理查询，无需启用 Raft 或远程登录审计。先升级所有 Logic，使用 `--reads` 启动并配置 `PRIVCHAT_MODERATION_DATABASE_URL`。另将 `PRIVCHAT_ADMIN_READ_DATABASE_URL` 指向同一 PostgreSQL 主库，使用专用只读角色。下例假设已创建 `admin_reader`，且该角色具有连接数据库和使用 public 模式的权限。

```sql
GRANT SELECT(user_id, username, display_name, avatar_url, user_type, status)
    ON public.privchat_users TO admin_reader;
GRANT SELECT(channel_id, channel_type, direct_user1_id, direct_user2_id, group_id, create_source, create_source_id)
    ON public.privchat_channels TO admin_reader;
GRANT SELECT(group_id, user_id, left_at)
    ON public.privchat_group_members TO admin_reader;
GRANT SELECT(message_id,channel_id,sender_id,pts,local_message_id,message_type,content,metadata,
             reply_to_message_id,created_at,updated_at,deleted,deleted_at,revoked,revoked_at,revoked_by,
             read_detail_expires_at) ON public.privchat_messages TO admin_reader;
GRANT SELECT(channel_id,pts,server_msg_id,message_type) ON public.privchat_commit_log TO admin_reader;
```

方法 119 负责管理端消息列表、关键词搜索、详情和频道锚点续读。Logic 额外使用一个最多一条连接的只读主库池，消息统计与管理消息查询共用这个池。远程查询失败时请求报错。

启用远程管理查询也会将私聊创建前的私人助理归属检查和服务端发送者类型查询交给 Logic。升级时先授权读取用户状态、频道来源和来源 ID，再更新 Logic，最后更新 Msg。Logic 在同一只读事务中识别助理和有效的归属频道。查询失败时禁止创建普通私聊或代发通知。Msg 提交助理消息时仍需在写事务内锁定双方账号和频道并复核归属。

Logic 启动时检查主库和列权限。这个连接池最多使用 4 个连接，默认事务只读。不要同时配置区域规划连接 `PRIVCHAT_MODERATION_PLAN_DATABASE_URL`。Raft 部署沿用[区域规划配置](REGIONAL_RAFT.md)。

所有 Logic 就绪后，在单 Msg 设置 `PRIVCHAT_REMOTE_ADMIN_READS=1` 并重启。管理端 URL 和 `X-Service-Key` 不变。私聊频道查找、系统发送者列表、非默认发送者类型检查和按频道发送时的收件人查询经 msgtrans 调用 Logic。升级前先补齐上述列权限。Logic 在同一条 SQL 中读取频道类型和收件人。私聊使用频道两端的用户 ID，群聊只包含尚未退出的成员。两人群仍按群聊处理。超过 8192 名有效群成员时拒绝本次发送，避免只投递部分成员。远端失败时请求报错。发送时仍需 Msg 写入事务中的账号行锁和角色复核，保留 Msg 的数据库权限。回退时先关闭 Msg 开关并重启，再撤掉 Logic 的独立连接池。

### 单 Msg 的管理端登录记录查询

已注册的单 Msg 可选用独立 Logic 查询登录日志列表、总数和详情。先在所有 Logic 节点使用 `--reads`，配置 `PRIVCHAT_MODERATION_DATABASE_URL`，并将 `PRIVCHAT_LOGIN_HISTORY_DATABASE_URL` 指向同一 PostgreSQL 主库。为后一个连接单独分配只需读取 `privchat_login_logs` 的账号。多 File 部署需保留原有的发布服务环境变量。

再在 Msg 设置 `PRIVCHAT_REMOTE_LOGIN_HISTORY=1` 并重启。管理 API 的地址和服务密钥不变。Logic 读取失败会返回错误，关闭该开关并重启可恢复本地查询。默认由内嵌 Logic 写入登录记录和通知回执。

### 单 Msg 的登录记录写入

先升级所有 Msg 和 Logic，再启用远程写入。所有启动路径都需要新版写入者锁。请勿混用旧版或在线切换到 Raft。Logic 需在上述查询配置之外设置 `PRIVCHAT_LOGIN_WRITE_DATABASE_URL`，指向与目录、Msg 相同的 PostgreSQL 主库。使用[单独的写入账号](../reports/embedded-roles.md#standalone-login-writes-through-logic)。Msg 同时设置 `PRIVCHAT_REMOTE_LOGIN_HISTORY=1` 和 `PRIVCHAT_REMOTE_LOGIN_WRITE=1` 后重启。调用只经已注册的 Msg 发出，Msg 仍持有数据库单写者锁。

上线前先运行新版 `privchat-logic migrate` 应用 `017_login_notice`，并向 Logic 写入账号授予 `privchat_login_notices` 表的 SELECT、INSERT、UPDATE 和 DELETE 权限。先升级全部 Logic，再升级 Msg。

远程写失败时不回退到本地写入，已完成的登录不受影响。启用系统消息后，符合首次设备和令牌时限条件的提醒随登录记录一起提交。即使 Msg 丢失登录写入回执，队列仍会保留提醒。Msg 每批领取最多 16 条，未确认的任务在 30 秒后可再次领取。系统消息按登录记录 ID 去重。确认代表消息已提交，客户端是否已读需另行查询。

停用远程写入或系统消息之前，先停新登录流量，确认 `SELECT count(*) FROM privchat_login_notices` 返回 0。回退时先关闭 Msg 写入开关并重启，等旧事务排空再移除 Logic 的写入连接。Raft 部署沿用 `PRIVCHAT_REMOTE_MODERATION=plan`，不启用此处的单 Msg 登录读写开关。

## 构建

从同级目录检出 privchat、privchat-protocol 和 msgtrans。必须使用包含 ConnectionInfo 来源信息、before_tls 和 on_upgrade 的配套 msgtrans 代码。Cargo.toml 使用相邻源码路径。业务协议依赖 flatc 25.12.19。Raft 直接编译仓库内的 Rust 类型。以下命令在 privchat 目录执行。

```sh
cargo build --release --workspace
# 也可以单独编译接入节点
cargo build --release -p privchat-gate
```

继续使用单体时，执行原来的 `cargo run` 或 `target/release/privchat --config-file config.toml`。不需要 Gate 密钥、种子节点或任何内部监听器。

## 使用独立进程

按 [快速开始](../README.zh-Hans.md) 准备数据库、Redis、配置、长期证书和服务密钥。迁移和管理子命令仍由 privchat 执行。切换前排空旧入口并停止原单体，保持数据库单实例锁。不要为拆分设置 PRIVCHAT_CLUSTER_MODE=multi。

### 新部署端口预检

同一网络命名空间内按实际监听分配端口。Gate 使用 9001–9099，9001 可供 TCP 与 QUIC/UDP 共用，9080 留给 WebSocket，避开私有管理 API 的 9090。Logic 使用 9101–9199，目录和独立投影可用 9101、9151。Msg 使用 9201–9299，每票分别配置 `msg`、`addr` 和可选 `ingress`。File 使用 9801–9899，控制面从 9801 开始，9880 保留给文件 HTTP。独立 File 后端当前只绑回环，生产环境由 HTTPS 代理转发，避免公开控制端口。

启动前用 Python 3.11 或安装了 `tomli` 的 Python 3.9+ 执行以下命令。每项可重复。只填写本机的监听，不填写远端种子或通告地址。下例检查两个 Gate、单 Msg、单 Logic 和两个 File。两个 File 的 HTTP 后端分别绑定回环 9881、9882，控制面使用 9801、9802。两个 Gate 使用不同的 TCP、QUIC 及 WS 监听。

```sh
python3 scripts/check_split_ports.py --probe \
  --gate gate-a.toml --gate gate-b.toml --logic logic.json \
  --msg 127.0.0.1:9201 --api 127.0.0.1:9090 \
  --file file-a.json --file file-b.json --file-proxy 127.0.0.1:9880
```

Raft 部署把 `--msg 地址` 换成每个本地投票节点的 `--voter raft.toml "$PRIVCHAT_MSG_BIND"`，预检只提取对应 node_id 的监听。若 File 自身绑定 9880，不再重复声明同址的反代。省略 `--probe` 可离线检查范围、保留端口和通配地址冲突。试绑结束即释放套接字，实际启动仍须检查绑定结果。预检不覆盖防火墙、证书、服务注册和动态生成的其他监听。单体及已有非标准端口部署无需启用此预检。

### 进程启动

**Msg 进程**读取原服务端配置。保留 HTTP Service API、数据库、定时任务和投递 outbox，只监听内部 TLS/TCP 消息端口。限制内部监听器只允许 Gate 访问。示例使用回环地址，跨主机部署时改成可达的私网地址。GATE_A_KEY、GATE_B_KEY 由部署方预先独立随机生成并通过密钥管理系统注入。每个密钥至少 32 字节，每个 Gate 使用不同身份。示例假定密钥为十六进制文本。

```sh
export PRIVCHAT_MSG_BIND=127.0.0.1:9201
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

## 压力和故障验收

完整复跑使用 `bash scripts/gate-msg-acceptance.sh`。需要同级 privchat-sdk 仓库的 accounts 示例包含 gate_load 模块。脚本会构建工作区和示例，执行 SDK 收敛测试、两种部署的三协议回归、设备替换、离线 PTS、离线撤回和下面的独立场景。请使用独占的本地测试环境，确保 Python 3、OpenSSL、PostgreSQL 工具、Redis 在 PATH 中。使用普通用户启动。每个场景单独创建回环数据库和随机端口。测试库使用 trust，仅适合隔离主机。

也可在构建后单独运行。例如 `bash scripts/gate-msg-e2e.sh multi --acceptance crash`。模式为 monolith 或 multi。压力和故障注入使用 TCP TLS。测试进程会向自己启动的子进程发送信号，数据库触发器仅安装在临时库中。

| --acceptance 参数 | 方法和失败条件 |
|---|---|
| load | 先跑一次基线，再用 8 个并发 SDK 进程跑 24 轮，每轮 3 个账户、5 个业务阶段。任一轮失败、超过 45 秒或消息/Commit/Outbox 不匹配均失败。每入口同时尝试 64 条不发业务请求的 TLS 连接，须保留 32 条。释放后再跑一次，耗时须低于基线两倍和 15 秒中的较大值 |
| burst | 4 对收发方同步起跑，每对发送 100 条消息。暂停其中一个收件人下行 12 秒，其他三组必须在此期间完成发送。第 51 条正常发送前各注入一次 Outbox 插入失败。检查无成功 ACK、无残留、PTS 连续，400 条成功 ACK 对应的 ID 和 PTS 与库中一致，接收方本地可见且不重复。含获取 PTS 的提交 P99 须低于 1 秒 |
| interrupt | 在临时 PostgreSQL 中用触发器阻塞 Outbox 写入。确认阻塞后强杀单体或 Msg，并终止对应的临时数据库会话。要求发送端无成功 ACK、无残留消息或 Commit，服务可重启 |
| crash | 丢弃发送端下行，确认库中已提交且本地仍待发。强杀发送端及单体或 Msg，重启并复用原设备目录，要求 60 秒内恢复同一消息 ID、单一 Commit、收件人时间线和已读状态 |
| gate | 仅 multi。在丢 ACK 后强杀发送端和对应 Gate。测试转发器摘除失效地址，检查经存活 Gate 恢复。未测试生产负载均衡器的健康检查 |
| stall | 满连接时暂停单体或 Msg 35 秒，超过 30 秒租约。恢复后拆分版要求两个 Gate 都重新注册，业务流程须在 45 秒内跑完 |

场景开启 `PRIVCHAT_DRAIN_STATS=1`，按秒打印汇总计数，默认关闭。释放连接后 20 秒内须连续两次观察到后端连接、执行中 Handler、认证会话及 Gate 会话、请求和投递全部为零。该检查不覆盖进程 RSS、操作系统网络缓冲或每个内部队列的字节数。

结果及限制见[验收记录](../reports/gate-msg-acceptance.md)。

## Release 容量验收

[第二轮记录](../reports/gate-msg-capacity.md)区分连接数、持续群聊、故障和长稳结果。使用同级工作区，先构建再启动。本机测试使用独立临时库，需要 PostgreSQL 工具、Redis、OpenSSL、Python 3 和足够的文件描述符。万连接压测客户端只绑定 127.0.0.1，使用 18000 到 44999 之间的可用源端口，避免挤占系统临时端口。不改系统网络参数。不要在生产主机上运行。

```sh
bash scripts/gate-msg-capacity.sh build
bash scripts/gate-msg-capacity.sh short
# 也可单独重放
bash scripts/gate-msg-e2e.sh multi --capacity group --groups 4
bash scripts/gate-msg-e2e.sh multi --capacity link
bash scripts/gate-msg-e2e.sh monolith --capacity connections
```

独立长稳复测可按下列方式保留日志。保持机器运行，睡眠或重启会影响结果。测试会建立持续约 24 小时的临时 PostgreSQL 和 Redis 进程，退出时清理。只允许在受信任的独占测试机运行。

```sh
umask 077
dir=".artifacts/capacity-$(date +%Y%m%d-%H%M%S)"
mkdir -p "$dir"
for mode in monolith multi; do
  bash scripts/gate-msg-capacity.sh soak "$mode" 86400 >"$dir/$mode.log" 2>&1 &
  echo $! >"$dir/$mode.pid"
done
wait
python3 scripts/gate_soak_status.py "$dir"
```

状态脚本可随时读取同一目录。退出码 0 表示两份完整的 1441 批日志均包含排空成功记录，2 表示尚在执行，1 表示失败、不完整或超过三分钟没有新样本。每分钟发送 100 条群消息。最终要求每条记录的 ID 和 PTS 与数据库一致，八个接收端本地消息集合完整，每组全部成功样本的 P99 小于 1 秒，各服务进程最后 60 个样本的 RSS 中位数相比第 61–120 个样本增长小于 256 MiB，退出前会话与在途计数归零。服务 RSS 合计超过 8 GiB 或磁盘可用空间不足 20 GiB 时，在批次检查点停止。

### Sender reads with independent Logic

For sync/submit, single Msg with a registered Logic channel writer uses
the same sender-scoped channel snapshot as regional Raft. A group read
requires active membership and an active delivery participant. Fetch
only the sender for the shared authorization check, retain group policy
checks, and never cache or fan out from this partial result. Direct reads
retain the canonical pair. Only a successful authoritative lookup with
no channel may produce the missing-channel validation error. Propagate
snapshot failures as service unavailable before committing anything.
Do not substitute a cached group or retry a write on a read failure.

### Standalone message lock budgets

For independent Logic, keep the writer-drain lock, initial writer check,
final lease check and writer recheck bounded by 200 ms per lock. Only
inside the authorized MessageCommit body, allow at most 1 s per lock,
including PostgreSQL relation extension during dispatch insertion. Honor
a stricter nonzero session lock_timeout in both phases. Use transaction
local settings and restore the fence budget before the final lease check.
Keep the existing four-second Logic request deadline across all phases.
A failed statement must abort the transaction. Never replay a write on an
ambiguous commit. Non-message commands retain their existing lock budget.

### Group posting policy for sync/submit

Logic reads active sender membership, per-user restrictions and the group
flags all_muted and allow_member_post in one PostgreSQL statement. Apply
this contract to the independent Logic writer and both embedded and remote
Raft planners. Check group read privileges at startup. The submit handler
must consume that exact snapshot and must not query group settings again
on Msg. Preserve owner/admin exemptions, individual restrictions and
ordered confirmation of regional refusals. Membership or policy changes
after this read remain subject to the existing commit checks.

For sender-scoped channel replies only, append an optional pair of booleans
(all_muted, allow_member_post) after the existing correlated snapshot.
Require the pair for a group and reject it for Direct or absent channels.
A missing group row, missing field, malformed or mixed-version response
fails closed. Upgrade Msg and Logic together. Full reads, client packets,
Raft log and WAL retain their existing formats. Never persist the pair in
a channel cache. Legacy full-channel send authorization continues to read
fresh policy through Logic storage. Regional mutations remain ordered.

### Logic group reads

The authenticated Msg-to-Logic moderation link reserves operation 79 for
group reads. The request carries three signed 64-bit big-endian IDs after
the grant and opcode. The group must be positive. Viewer and target both
zero select internal policy, a positive viewer alone selects public
settings for an active member, and two positive users select the group
friendship rule. A target without a viewer is invalid. Echo the three
IDs and validate the response scope and length. Use the existing trace
metadata and read admission deadline. A failed lookup must not fall back
to a local database or a permissive default.

Embedded Logic and remote Logic use the same PostgreSQL queries. Settings
come from one active-group and active-membership snapshot, including
group timestamps, description, announcement and forwarding restrictions.
An absent group or inactive membership returns forbidden for public
settings without disclosing the distinction. The friendship rule checks
both active group members, permits owner/admin exemptions on either side
and leaves personal privacy enforcement to the caller. Return only the
decision for this scope. The generic internal policy read cannot serve
as proof of membership. The standalone writer and Raft planner need
SELECT on forbid_forward in addition to existing group columns.

### Standalone group settings writes

A standalone Msg using independent Logic sends a bounded settings patch
(operation 80, maximum 64 KiB) to the channel writer. Include the group
and authenticated operator, never an operator supplied by the payload.
Use the existing Msg lease and writer transaction. Recheck the active
group and operator membership under lock. Only the owner may change
settings. The dedicated mute operation permits active administrators
and carries only the mute flag. Reject invalid join modes and capacities
below current membership. Commit policy, description, announcement and
capacity in one update, preserving omitted fields. Only after commit
may Msg invalidate caches or publish notices. A lost reply does not
authorize a local fallback. Keep embedded writes on the same PostgreSQL
logic. Raft uses its existing ordered policy change and never this RPC.
Grant channel_writer UPDATE on the policy, description, settings, capacity
and updated_at columns and USAGE on privchat_group_sync_version_seq.

### 单 Region 四服务目录检查

启用上述跟随入口后，在能访问 PostgreSQL 主库且持有 Logic 目录配置的管理机上运行以下命令。需要 Python 3.9+、psql 和对主库 `public.privchat_service_slots` 的 SELECT 权限。通过 libpq 服务文件和密码文件配置连接。

```sh
PGSERVICE=privchat-test-primary python3 scripts/check_split_directory.py /etc/privchat/logic.json
```

该检查针对多 Gate、3 或 5 个 routed Msg、多独立 File 和一个签发身份的联调配置。Logic JSON 的 `peers` 应包含所有预期在线身份，其中 `logic` 角色指签发客户端，目录监听进程本身不占租约。含额外离线测试签发身份的故障注入配置不适用。

脚本在一次只读事务内按数据库时间检查租约、地址、能力和就绪位。预期恰好一个 Msg 就绪值为 1，其余为 16。退出码 0 表示目录快照符合预期，1 表示节点缺失、状态不符或存在意外活动身份，2 表示无法检查（含连接到恢复中的备库）。切主期间可在租约刷新后复查。检查通过后仍需用 SDK 验证两个 Gate 的登录、收发与补拉，并实际上传和下载文件。目录快照无法证明 Logic 当前可达、Raft 多数派健康或文件内容完整。
