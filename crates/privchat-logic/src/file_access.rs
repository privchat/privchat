//! Attachment authorization uses the primary and never a membership cache.
use crate::file_upload::FileUploadRepository;
use anyhow::{ensure, Result};
use privchat_internal::{
    file_access::{Access, AttachmentAccessDecision, CandidateSource},
    file_upload::FileMetadata,
};
use sqlx::{PgConnection, PgPool};

/// 一个文件的引用现状：由调用方把 IO 查好再传进来（纯决策，便于单测）。
///
/// 三个字段各自回答一个独立问题，**不能互相推导**：
/// - `has_any_reference`：这个文件有没有被任何消息引用过（含已撤回/已删除的）。
///   `false` = pending（上传了还没发出去）。
/// - `requester_is_member_of_a_live_reference`：请求者是不是**某条仍然有效**的引用
///   消息所在会话的成员。这是放行的正条件。
/// - `uploader_id` / `requester_id`：pending 阶段唯一的判据。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileAccessFacts {
    pub requester_id: u64,
    pub uploader_id: u64,
    pub has_any_reference: bool,
    pub requester_is_member_of_a_live_reference: bool,
}

/// 附件访问授权纯决策（无 IO；MEDIA_REFERENCE_AND_FORWARD_SPEC §4.1）。
///
/// ```text
/// 放行 ⟺ 存在一条引用该文件的消息 M，且
///          M.deleted = false AND M.revoked = false
///          AND requester 是 M.channel_id 的成员
///      或  文件尚未被任何消息引用（pending）AND requester == uploader
/// ```
///
/// 🔴 授权主体是 **requester**，不是 sender。写成 sender 会变成
/// 「A 发的消息，B 下载时按 A 的权限放行」。
///
/// 🔴 uploader 身份**不能**绕过成员校验：文件一旦被消息引用，就只看会话成员关系。
/// 否则上传者可以下载自己被转发到陌生群里的那份，反过来也给了「先上传再蹭权限」的口子。
///
/// 🔴 「有引用但全都失效」≠「没有引用」。前者拒绝（撤回后不该再能下载），
/// 后者回落 uploader（还没发出去，只有自己能看）。
pub fn authorize_file_access(facts: FileAccessFacts) -> bool {
    if facts.has_any_reference {
        facts.requester_is_member_of_a_live_reference
    } else {
        facts.requester_id == facts.uploader_id
    }
}

pub async fn lookup(pool: &PgPool, user: u64, file: u64) -> Result<Access> {
    ensure!(
        file > 0 && file <= i64::MAX as u64 && user > 0,
        "invalid file lookup"
    );
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await?;
    let Some(mut meta) = FileUploadRepository::get_by_file_id_within(&mut tx, file).await? else {
        tx.commit().await?;
        return Ok(Access::Missing);
    };
    let verdict = decision(&mut tx, &meta, user).await?;
    tx.commit().await?;
    if !verdict.authorized {
        return Ok(Access::Denied);
    }
    meta.uploader_ip = None;
    meta.business_id = None;
    meta.business_type = None;
    Ok(Access::Allowed(verdict.source, Box::new(meta)))
}

pub async fn decide(
    pool: &PgPool,
    meta: &FileMetadata,
    user: u64,
) -> Result<AttachmentAccessDecision> {
    decision(&mut *pool.acquire().await?, meta, user).await
}

async fn decision(
    conn: &mut PgConnection,
    meta: &FileMetadata,
    user: u64,
) -> Result<AttachmentAccessDecision> {
    ensure!(user > 0, "missing attachment requester");
    let legacy = meta
        .business_id
        .as_deref()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|v| *v > 0);
    // A broken binding must never make a previously shared file pending.
    // Count distinct (channel,live) pairs as in the original API. Bound the
    // result even if a popular file has many thousands of forwarded copies.
    let (standby, refs, count, member): (bool, bool, i64, bool) = sqlx::query_as(r#"
        WITH refs AS (
            SELECT DISTINCT m.channel_id, NOT m.deleted AND NOT m.revoked AS live
            FROM privchat_message_file_refs r
            JOIN privchat_messages m ON m.message_id=r.message_id AND m.created_at=r.message_created_at
            WHERE r.file_id=$1
        ), candidates AS (
            SELECT * FROM refs
            UNION ALL
            SELECT channel_id, NOT deleted AND NOT revoked FROM privchat_messages
            WHERE message_id=$2 AND NOT EXISTS (SELECT 1 FROM refs)
        )
        SELECT pg_is_in_recovery(), EXISTS(SELECT 1 FROM refs), (SELECT count(*) FROM candidates),
            EXISTS(SELECT 1 FROM candidates m JOIN privchat_channels c USING(channel_id)
                WHERE m.live AND (
                    (c.channel_type=0 AND $3 IN (c.direct_user1_id,c.direct_user2_id))
                    OR (c.channel_type=1 AND EXISTS (SELECT 1 FROM privchat_group_members g
                        WHERE g.group_id=c.channel_id AND g.user_id=$3 AND g.left_at IS NULL))
                    OR (c.channel_type NOT IN (0,1) AND EXISTS (SELECT 1 FROM privchat_channel_participants p
                        WHERE p.channel_id=c.channel_id AND p.user_id=$3 AND p.left_at IS NULL))))
    "#).bind(i64::try_from(meta.file_id)?)
        .bind(legacy.and_then(|id| i64::try_from(id).ok()))
        .bind(i64::try_from(user)?).fetch_one(conn).await?;
    ensure!(!standby, "attachment authorization requires a primary");
    let source = if refs {
        CandidateSource::ReferenceTable
    } else if legacy.is_some() {
        CandidateSource::LegacyBusinessId
    } else {
        CandidateSource::PendingUpload
    };
    Ok(AttachmentAccessDecision {
        authorized: authorize_file_access(FileAccessFacts {
            requester_id: user,
            uploader_id: meta.uploader_id,
            has_any_reference: refs || legacy.is_some(),
            requester_is_member_of_a_live_reference: member,
        }),
        source,
        candidate_count: count.try_into()?,
    })
}
