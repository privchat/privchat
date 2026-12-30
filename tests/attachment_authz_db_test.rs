// 附件加密 v1 — file/get_url 访问授权 RC-gate（DB-backed）。
//
// 🔴 这个文件曾经**复刻**了一份 get_url 的鉴权组合。那份抄件的后果是：改了 RPC
// 的判据，先炸的是测试，而测试证明的只是抄件自洽。现在统一调
// `service::attachment_authorization::resolve_attachment_access` —— 判定只有一份。
//
// 用真实 repo/service 打到真库，覆盖 ATTACHMENT_ENCRYPTION_SPEC §授权 的 7 条规则：
//   1. 发送附件后 file.business_id = message_id（绑定机制 / update_business）
//   2. thumbnail_file_id 同样绑定 message_id
//   3. channel member 调 get_url 成功（授权通过）
//   4. 非 channel member forbidden——拿不到 URL，也就拿不到密钥
//   5. pending file（未绑定 business）只有 uploader 可 get_url
//   6. broken business_id（指向不存在的 message）→ forbidden（不 fallback 放行）
//
// 🔴 per-file `cek` 已经不存在了：密钥是**全站**的，按对象行的 `encryption_key_id`
// 选一把。所以这里不再断言"这个文件的 cek 是什么"——授权是这个文件的事，
// 密钥选取与"漏配必须 fail-closed"是 `rpc::file::get_url` 的事，那三条门禁
// （明文摘要 / 缺密钥 ATTACHMENT_KEY_UNAVAILABLE / 判据按当前格式版本）在那边，
// 且都做过变异验证。
//
// gate：未配 PRIVCHAT_TEST_DATABASE_URL / DATABASE_URL 时跳过。

use std::sync::{Arc, OnceLock};

use sqlx::postgres::PgPoolOptions;

use privchat::model::file_upload::{AttachmentObject, FileMetadata, FileType};
use privchat::repository::{FileUploadRepository, PgChannelRepository, PgMessageRepository};
use privchat::service::attachment_authorization::resolve_attachment_access;
use privchat::service::ChannelService;

// 测试 ID 命名空间（避免与其它测试 / 真实数据冲突）。
const MEMBER_UID: i64 = 9_940_001;
const UPLOADER_UID: i64 = 9_940_002;
const STRANGER_UID: i64 = 9_940_003;
const CHANNEL_ID: i64 = 9_941_001;
const MESSAGE_ID: i64 = 9_942_001;
const MISSING_MESSAGE_ID: i64 = 9_942_999; // 故意不建对应 message 行
const FILE_V1_BOUND: u64 = 9_943_001;
const FILE_V0_BOUND: u64 = 9_943_002;
const FILE_THUMB_BOUND: u64 = 9_943_003;
const FILE_PENDING: u64 = 9_943_004;
const FILE_BROKEN: u64 = 9_943_005;
const FILE_BIND_MAIN: u64 = 9_943_006;
const FILE_BIND_THUMB: u64 = 9_943_007;
const FILE_SHARED: u64 = 9_943_008;
const MESSAGE_ID_2: i64 = 9_942_002;

// Both DB-backed cases intentionally share this fixed fixture namespace. Keep
// them serial so one case cannot clean up rows while the other is asserting.
fn fixture_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

async fn open_test_pool() -> Option<Arc<sqlx::PgPool>> {
    // 🔴 缺库默认 panic。评审实测过：没有 DATABASE_URL 时这三条测试全部跳过，
    // 结果却显示通过——那样的「绿」不能证明 SQL 契约执行过。
    let url = privchat::require_test_database_url()?;
    // 🔴 连接失败也不能吞：地址配了但连不上时，`.ok()?` 会让测试跳过并记「通过」。
    // 这比缺变量更隐蔽——CI 里数据库没起来，门禁照样是绿的。
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect(&url)
        .await
        .unwrap_or_else(|e| panic!("连接测试数据库失败（{url}）: {e}"));
    Some(Arc::new(pool))
}

async fn ensure_user(pool: &sqlx::PgPool, user_id: i64, username: &str) {
    let qr_key = privchat::rpc::qr::generate_qr_key();
    sqlx::query(
        r#"
        INSERT INTO privchat_users (user_id, username, display_name, qr_key)
        VALUES ($1, $2, $2, $3)
        ON CONFLICT (user_id) DO UPDATE SET username = EXCLUDED.username
        "#,
    )
    .bind(user_id)
    .bind(username)
    .bind(&qr_key)
    .execute(pool)
    .await
    .expect("ensure user");
}

/// Direct（私聊）频道：channel_type=0，direct_user1/2 必填，group_id NULL（满足 CHECK 约束）。
async fn ensure_direct_channel(pool: &sqlx::PgPool, channel_id: i64, u1: i64, u2: i64) {
    sqlx::query(
        r#"
        INSERT INTO privchat_channels (channel_id, channel_type, direct_user1_id, direct_user2_id)
        VALUES ($1, 0, $2, $3)
        ON CONFLICT (channel_id) DO NOTHING
        "#,
    )
    .bind(channel_id)
    .bind(u1)
    .bind(u2)
    .execute(pool)
    .await
    .expect("ensure direct channel");
}

async fn ensure_participant(pool: &sqlx::PgPool, channel_id: i64, user_id: i64) {
    sqlx::query(
        r#"
        INSERT INTO privchat_channel_participants (channel_id, user_id, role, joined_at, left_at)
        VALUES ($1, $2, 2, now_millis(), NULL)
        ON CONFLICT (channel_id, user_id) DO UPDATE SET left_at = NULL
        "#,
    )
    .bind(channel_id)
    .bind(user_id)
    .execute(pool)
    .await
    .expect("ensure participant");
}

async fn ensure_message(pool: &sqlx::PgPool, message_id: i64, channel_id: i64, sender_id: i64) {
    sqlx::query(
        r#"
        INSERT INTO privchat_messages (message_id, channel_id, sender_id, pts, message_type, content)
        VALUES ($1, $2, $3, 1, 1, '[image]')
        ON CONFLICT DO NOTHING
        "#,
    )
    .bind(message_id)
    .bind(channel_id)
    .bind(sender_id)
    .execute(pool)
    .await
    .expect("ensure message");
}

/// 预置一条**已发布对象**行，返回它的 object_id。
///
/// 🔴 身份与物理坐标都在对象行上，文件行只是一条引用。所以 fixture 必须先建对象
/// 再建引用——直接往 `privchat_file_uploads` 塞 file_size/file_path 的老写法不成立了。
async fn seed_object(pool: &sqlx::PgPool, file_id: u64, key_id: i16) -> u64 {
    let digest = format!("{file_id:064x}");
    // 同一份 fixture 反复跑：孤儿对象会撞 plaintext_sha256 唯一约束。
    let _ = sqlx::query(
        "DELETE FROM privchat_attachment_objects o WHERE o.plaintext_sha256 = $1 \
         AND NOT EXISTS (SELECT 1 FROM privchat_file_uploads u WHERE u.object_id = o.object_id)",
    )
    .bind(&digest)
    .execute(pool)
    .await;
    sqlx::query_scalar::<_, i64>(
        "INSERT INTO privchat_attachment_objects \
         (plaintext_sha256, plaintext_size, sealed_sha256, sealed_size, file_path, \
          storage_source_id, format_version, encryption_key_id) \
         VALUES ($1, 64, $2, 132, $3, 0, 1, $4) RETURNING object_id",
    )
    .bind(&digest)
    .bind(format!("{:064x}", file_id + 1))
    .bind(format!("public/chat/message/202601/test_{file_id}"))
    .bind(key_id)
    .fetch_one(pool)
    .await
    .expect("seed object") as u64
}

/// 一条引用行。
///
/// 🔴 加密参数不再是**每个文件**一份：`cek` / `encryption_version` 已经没有了，
/// 取而代之的是对象行上的 `encryption_key_id` —— 指向一把**全站**密钥。所以这里
/// 也不再有"这个文件的 cek 是什么"可断言；能断言的是授权判定本身，以及
/// 服务端会按对象记录的 key_id 去取哪一把（那条在 `rpc::file::get_url` 的单测里，
/// 连同"密钥漏配必须 fail-closed"一起，带变异验证）。
async fn file_meta(
    pool: &sqlx::PgPool,
    file_id: u64,
    uploader_id: i64,
    business_id: Option<i64>,
) -> FileMetadata {
    let object_id = seed_object(pool, file_id, 1).await;
    FileMetadata {
        file_id,
        original_filename: "a.png".to_string(),
        original_size: None,
        file_type: FileType::Image,
        mime_type: "image/png".to_string(),
        uploader_id: uploader_id as u64,
        uploader_ip: None,
        uploaded_at: 1_767_200_000_000,
        width: None,
        height: None,
        business_type: business_id.map(|_| "message".to_string()),
        business_id: business_id.map(|id| id.to_string()),
        object: AttachmentObject {
            object_id,
            plaintext_sha256: format!("{file_id:064x}"),
            plaintext_size: 64,
            sealed_sha256: format!("{:064x}", file_id + 1),
            sealed_size: 132,
            file_path: format!("public/chat/message/202601/test_{file_id}"),
            storage_source_id: 0,
            format_version: 1,
            encryption_key_id: 1,
        },
    }
}

/// 走 get_url 用的**同一个**判定入口。
///
/// 🔴 只回"授权与否"：未授权时 RPC 在这一步就返回 403，既不签 URL 也不取密钥
/// （取密钥那步在授权之后，见 `rpc::file::get_url`）。所以"未授权拿不到 URL 和
/// 密钥"在这里的可观测形式就是这个 false。
async fn resolve_get_url(
    file_repo: &FileUploadRepository,
    msg_repo: &PgMessageRepository,
    channel_service: &ChannelService,
    file_id: u64,
    user_id: u64,
) -> bool {
    let meta = file_repo
        .get_by_file_id(file_id)
        .await
        .expect("query file")
        .expect("file exists");

    let authorized = resolve_attachment_access(msg_repo, channel_service, &meta, user_id)
        .await
        .expect("授权判定不该因数据库故障而不可用")
        .authorized;
    let actual = privchat_logic::file_access::lookup(msg_repo.pool(), user_id, file_id)
        .await.expect("download lookup");
    use privchat_internal::file_access::Access;
    match actual {
        Access::Allowed(_, row) => {
            assert_eq!(row.file_id, file_id);
            assert!(row.uploader_ip.is_none());
            assert!(authorized);
        }
        Access::Denied => assert!(!authorized),
        Access::Missing => panic!("fixture should be visible"),
    }
    authorized
}

async fn cleanup(pool: &sqlx::PgPool, file_repo: &FileUploadRepository) {
    for fid in [
        FILE_V1_BOUND,
        FILE_V0_BOUND,
        FILE_THUMB_BOUND,
        FILE_PENDING,
        FILE_BROKEN,
        FILE_BIND_MAIN,
        FILE_BIND_THUMB,
        FILE_SHARED,
    ] {
        let _ = file_repo.delete(fid).await;
    }
    // message / participant 随 channel CASCADE；先删 channel 再删 user。
    let _ = sqlx::query("DELETE FROM privchat_channels WHERE channel_id = $1")
        .bind(CHANNEL_ID)
        .execute(pool)
        .await;
    for uid in [MEMBER_UID, UPLOADER_UID, STRANGER_UID] {
        let _ = sqlx::query("DELETE FROM privchat_users WHERE user_id = $1")
            .bind(uid)
            .execute(pool)
            .await;
    }
}

async fn seed_common(pool: &sqlx::PgPool) {
    ensure_user(pool, MEMBER_UID, "attach_authz_member").await;
    ensure_user(pool, UPLOADER_UID, "attach_authz_uploader").await;
    ensure_user(pool, STRANGER_UID, "attach_authz_stranger").await;
    ensure_direct_channel(pool, CHANNEL_ID, MEMBER_UID, UPLOADER_UID).await;
    ensure_participant(pool, CHANNEL_ID, MEMBER_UID).await;
    ensure_participant(pool, CHANNEL_ID, UPLOADER_UID).await;
    ensure_message(pool, MESSAGE_ID, CHANNEL_ID, UPLOADER_UID).await;
}

#[tokio::test]
async fn attachment_get_url_authz_rc_gate() {
    let _fixture_guard = fixture_lock().lock().await;
    let Some(pool) = open_test_pool().await else {
        eprintln!("skip attachment_get_url_authz_rc_gate: DATABASE_URL not configured");
        return;
    };
    let file_repo = FileUploadRepository::new(pool.clone());
    let msg_repo = PgMessageRepository::new(pool.clone());
    let channel_repo = Arc::new(PgChannelRepository::new(pool.clone()));
    let channel_service = ChannelService::new_with_repository(channel_repo);

    cleanup(&pool, &file_repo).await;
    seed_common(&pool).await;

    // 绑定到 channel 内 message 的文件：v1（带 cek）、v0（legacy）、缩略图（v1）。
    file_repo
        .insert(&file_meta(&pool, FILE_V1_BOUND, UPLOADER_UID, Some(MESSAGE_ID)).await)
        .await
        .expect("insert v1 bound");
    file_repo
        .insert(&file_meta(&pool, FILE_V0_BOUND, UPLOADER_UID, Some(MESSAGE_ID)).await)
        .await
        .expect("insert v0 bound");
    file_repo
        .insert(&file_meta(&pool, FILE_THUMB_BOUND, UPLOADER_UID, Some(MESSAGE_ID)).await)
        .await
        .expect("insert thumb bound");
    // pending：无 business 绑定。
    file_repo
        .insert(&file_meta(&pool, FILE_PENDING, UPLOADER_UID, None).await)
        .await
        .expect("insert pending");
    // broken：business_id 指向不存在的 message。
    file_repo
        .insert(&file_meta(&pool, FILE_BROKEN, UPLOADER_UID, Some(MISSING_MESSAGE_ID)).await)
        .await
        .expect("insert broken");

    // 用 closure 简化断言。
    macro_rules! resolve {
        ($fid:expr, $uid:expr) => {
            resolve_get_url(&file_repo, &msg_repo, &channel_service, $fid, $uid as u64).await
        };
    }

    // 3) channel member 调 get_url 成功，返回 cek。
    let ok = resolve!(FILE_V1_BOUND, MEMBER_UID);
    assert!(ok, "case3: member must be authorized");

    // 4) 非 channel member forbidden（拿不到 cek）。
    let ok = resolve!(FILE_V1_BOUND, STRANGER_UID);
    assert!(!ok, "case4: stranger must be forbidden");

    // 7) legacy v0 授权规则一样（member ok / stranger forbidden），但 cek=null。
    let ok = resolve!(FILE_V0_BOUND, MEMBER_UID);
    assert!(ok, "case7: v0 member authorized");
    let ok = resolve!(FILE_V0_BOUND, STRANGER_UID);
    assert!(!ok, "case7: v0 stranger forbidden (same authz)");

    // 2) 缩略图（独立 file_id）绑定同一 message，授权同主文件。
    let ok = resolve!(FILE_THUMB_BOUND, MEMBER_UID);
    assert!(ok, "case2: thumbnail file member authorized");
    let ok = resolve!(FILE_THUMB_BOUND, STRANGER_UID);
    assert!(!ok, "case2: thumbnail stranger forbidden");

    // 5) pending file（未绑定）只有 uploader 可 get_url。
    let ok = resolve!(FILE_PENDING, UPLOADER_UID);
    assert!(ok, "case5: pending uploader authorized");
    let ok = resolve!(FILE_PENDING, MEMBER_UID);
    assert!(!ok, "case5: pending non-uploader forbidden");
    let ok = resolve!(FILE_PENDING, STRANGER_UID);
    assert!(!ok, "case5: pending stranger forbidden");

    // 6) broken binding（business_id 指向不存在 message）→ forbidden，连 uploader 也不放行。
    let ok = resolve!(FILE_BROKEN, UPLOADER_UID);
    assert!(!ok, "case6: broken binding forbidden even for uploader");
    let ok = resolve!(FILE_BROKEN, MEMBER_UID);
    assert!(!ok, "case6: broken binding forbidden for member");

    cleanup(&pool, &file_repo).await;
}

#[tokio::test]
async fn attachment_file_and_thumbnail_bind_to_message() {
    let _fixture_guard = fixture_lock().lock().await;
    let Some(pool) = open_test_pool().await else {
        eprintln!(
            "skip attachment_file_and_thumbnail_bind_to_message: DATABASE_URL not configured"
        );
        return;
    };
    let file_repo = FileUploadRepository::new(pool.clone());

    cleanup(&pool, &file_repo).await;
    seed_common(&pool).await;

    // 模拟发送：先是 pending（无 business），随后 send_message_handler 绑定到 message。
    file_repo
        .insert(&file_meta(&pool, FILE_BIND_MAIN, UPLOADER_UID, None).await)
        .await
        .expect("insert main pending");
    file_repo
        .insert(&file_meta(&pool, FILE_BIND_THUMB, UPLOADER_UID, None).await)
        .await
        .expect("insert thumb pending");

    use privchat_logic::file_upload::bind_message;
    let mut tx = pool.begin().await.unwrap();
    for fid in [FILE_BIND_MAIN as i64, FILE_BIND_THUMB as i64] {
        assert!(!bind_message(&mut tx, fid, STRANGER_UID, MESSAGE_ID).await.unwrap());
        assert!(bind_message(&mut tx, fid, UPLOADER_UID, MESSAGE_ID).await.unwrap());
        assert!(bind_message(&mut tx, fid, UPLOADER_UID, MESSAGE_ID).await.unwrap());
        assert!(!bind_message(&mut tx, fid, UPLOADER_UID, MESSAGE_ID_2).await.unwrap());
    }
    tx.rollback().await.unwrap();

    // A failed message transaction must leave both handles available.
    let mut tx = pool.begin().await.unwrap();
    for fid in [FILE_BIND_MAIN as i64, FILE_BIND_THUMB as i64] {
        assert!(bind_message(&mut tx, fid, UPLOADER_UID, MESSAGE_ID_2).await.unwrap());
    }
    tx.commit().await.unwrap();

    for fid in [FILE_BIND_MAIN, FILE_BIND_THUMB] {
        let meta = file_repo
            .get_by_file_id(fid)
            .await
            .expect("query")
            .expect("exists");
        assert_eq!(
            meta.business_type.as_deref(),
            Some("message"),
            "file {fid} business_type"
        );
        assert_eq!(
            meta.business_id.as_deref(),
            Some(MESSAGE_ID_2.to_string().as_str()),
            "file {fid} business_id == message_id"
        );
    }

    cleanup(&pool, &file_repo).await;
}

/// 授权判定读库，不读 ChannelService 的内存缓存。
///
/// 🔴 `get_channel_members` 命中缓存就直接返回。授权走它的话，缓存陈旧多久，
/// 已经退群的人就还能读多久附件——不是微秒级窗口，是缓存的生命周期。
///
/// 这里先把成员关系读进 ChannelService 的缓存（模拟「进程里已经缓存过」），
/// 然后只改数据库让他退群，缓存不动。判定必须按库里的事实拒绝。
#[tokio::test]
async fn authorization_reads_membership_from_the_database_not_the_cache() {
    let _fixture_guard = fixture_lock().lock().await;
    let Some(pool) = open_test_pool().await else {
        eprintln!("skip: DATABASE_URL not configured");
        return;
    };
    let file_repo = FileUploadRepository::new(pool.clone());
    let msg_repo = PgMessageRepository::new(pool.clone());
    let channel_repo = Arc::new(PgChannelRepository::new(pool.clone()));
    let channel_service = ChannelService::new_with_repository(channel_repo);

    cleanup(&pool, &file_repo).await;
    seed_common(&pool).await;
    file_repo
        .insert(&file_meta(&pool, FILE_V1_BOUND, UPLOADER_UID, None).await)
        .await
        .expect("insert file");
    sqlx::query(
        r#"
        INSERT INTO privchat_message_file_refs
            (message_id, message_created_at, file_id, role, ordinal, created_at)
        SELECT $1, m.created_at, $2, 0, 0, m.created_at
        FROM privchat_messages m WHERE m.message_id = $1
        ON CONFLICT DO NOTHING
        "#,
    )
    .bind(MESSAGE_ID)
    .bind(FILE_V1_BOUND as i64)
    .execute(pool.as_ref())
    .await
    .expect("insert ref");

    let meta = file_repo
        .get_by_file_id(FILE_V1_BOUND)
        .await
        .expect("read file")
        .expect("file exists");

    // 前提：现在是有权的，并且让 ChannelService 把成员关系读进缓存。
    let before = resolve_attachment_access(&msg_repo, &channel_service, &meta, MEMBER_UID as u64)
        .await
        .expect("authorization available");
    assert!(before.authorized, "前提：退群之前有权读");
    let _ = channel_service
        .get_channel_members(&(CHANNEL_ID as u64))
        .await
        .expect("warm the cache");

    // 只改数据库让他离开，**不碰缓存**。
    sqlx::query(
        "UPDATE privchat_channel_participants SET left_at = now_millis() \
          WHERE channel_id = $1 AND user_id = $2",
    )
    .bind(CHANNEL_ID)
    .bind(MEMBER_UID)
    .execute(pool.as_ref())
    .await
    .expect("leave");
    sqlx::query(
        "UPDATE privchat_channels SET direct_user1_id = $2, direct_user2_id = $3 \
          WHERE channel_id = $1 AND channel_type = 0",
    )
    .bind(CHANNEL_ID)
    .bind(UPLOADER_UID)
    .bind(STRANGER_UID)
    .execute(pool.as_ref())
    .await
    .expect("rewrite direct pair");

    let after = resolve_attachment_access(&msg_repo, &channel_service, &meta, MEMBER_UID as u64)
        .await
        .expect("authorization available");
    assert!(
        !after.authorized,
        "🔴 库里已经不是成员了还放行——判定读的是缓存，不是事实"
    );

    cleanup(&pool, &file_repo).await;
}

/// 引用表语义的两条新契约（MEDIA_REFERENCE_AND_FORWARD_SPEC §4.1 / §4.3）。
///
/// 1. 撤回一条消息 → 它的引用不再授权（旧实现的洞：软删 + 裸查 channel_id）。
/// 2. 同一个文件被两条消息引用，撤回其中一条 → 另一条照常授权。
///    这就是转发副本必须活下来的性质：源消息被撤回，转发出去的那条不受影响。
#[tokio::test]
async fn a_revoked_reference_stops_authorizing_but_a_sibling_reference_still_does() {
    let _fixture_guard = fixture_lock().lock().await;
    let Some(pool) = open_test_pool().await else {
        eprintln!("skip revoked reference test: DATABASE_URL not configured");
        return;
    };
    let file_repo = FileUploadRepository::new(pool.clone());
    let msg_repo = PgMessageRepository::new(pool.clone());
    let channel_repo = Arc::new(PgChannelRepository::new(pool.clone()));
    let channel_service = ChannelService::new_with_repository(channel_repo);

    cleanup(&pool, &file_repo).await;
    seed_common(&pool).await;
    ensure_message(&pool, MESSAGE_ID_2, CHANNEL_ID, UPLOADER_UID).await;

    // 文件没有 business_id —— 授权只能来自引用表，正是转发副本的形态。
    file_repo
        .insert(&file_meta(&pool, FILE_SHARED, UPLOADER_UID, None).await)
        .await
        .expect("insert shared file");

    let insert_ref = |message_id: i64| {
        let pool = pool.clone();
        async move {
            sqlx::query(
                r#"
                INSERT INTO privchat_message_file_refs
                    (message_id, message_created_at, file_id, role, ordinal, created_at)
                SELECT $1, m.created_at, $2, 0, 0, m.created_at
                FROM privchat_messages m WHERE m.message_id = $1
                ON CONFLICT DO NOTHING
                "#,
            )
            .bind(message_id)
            .bind(FILE_SHARED as i64)
            .execute(pool.as_ref())
            .await
            .expect("insert ref");
        }
    };
    insert_ref(MESSAGE_ID).await;
    insert_ref(MESSAGE_ID_2).await;

    let member_can_read = || async {
        let meta = file_repo
            .get_by_file_id(FILE_SHARED)
            .await
            .expect("query")
            .expect("exists");
        resolve_attachment_access(&msg_repo, &channel_service, &meta, MEMBER_UID as u64)
            .await
            .expect("授权判定可用")
            .authorized
    };

    assert!(member_can_read().await, "两条引用都有效时当然放行");

    sqlx::query("UPDATE privchat_messages SET revoked = true WHERE message_id = $1")
        .bind(MESSAGE_ID)
        .execute(pool.as_ref())
        .await
        .expect("revoke first");
    assert!(
        member_can_read().await,
        "撤回其中一条，另一条仍然有效 —— 转发副本不该被源消息的撤回带走",
    );

    sqlx::query("UPDATE privchat_messages SET revoked = true WHERE message_id = $1")
        .bind(MESSAGE_ID_2)
        .execute(pool.as_ref())
        .await
        .expect("revoke second");
    assert!(
        !member_can_read().await,
        "引用全部失效后必须拒绝（§4.2 的洞）",
    );

    let meta = file_repo
        .get_by_file_id(FILE_SHARED)
        .await
        .expect("query")
        .expect("exists");
    assert!(
        !resolve_attachment_access(&msg_repo, &channel_service, &meta, UPLOADER_UID as u64)
            .await
            .expect("授权判定可用")
            .authorized,
        "上传者也不能靠身份绕过",
    );

    cleanup(&pool, &file_repo).await;
    let _ = sqlx::query("DELETE FROM privchat_messages WHERE message_id = $1")
        .bind(MESSAGE_ID_2)
        .execute(pool.as_ref())
        .await;
}
