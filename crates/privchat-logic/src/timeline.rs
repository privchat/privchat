//! Timeline projection inside the caller's fenced PostgreSQL transaction.
use anyhow::{ensure, Context, Result};
use privchat_internal::timeline::{Event, MessageDeliveryReceiptRecord as Receipt};
use serde_json::Value;
use sqlx::{Postgres, Transaction};

/// 把频道的 message head 推进到这条消息（V019）。
///
/// 三条产生消息的路径共用同一段 SQL，别各写各的：排序键一旦漂移，回填值与运行期值
/// 就会从此对不上，而这种不一致只在客户端补历史时才显形。
///
/// - `deleted = false` 由调用方保证（新消息不可能是软删的）；
/// - revoked 仍算数：撤回只清内容，消息仍占时间线位置；
/// - 只在真的更靠前时才写。`privchat_channels` 上有 BEFORE UPDATE 触发器会重分配
///   sync_version，无谓的写会让该频道所有在线成员重新同步一遍。
macro_rules! advance_channel_head {
    ($extra:literal) => {
        concat!(
            r#"
    UPDATE privchat_channels
    SET server_latest_message_pts = $2,
        server_latest_message_id  = $3
    "#,
            $extra,
            r#"
    WHERE channel_id = $1
      AND (server_latest_message_pts, server_latest_message_id)
          IS DISTINCT FROM ($2, $3)
      AND ($2, $3) > (
            COALESCE(server_latest_message_pts, -1),
            COALESCE(server_latest_message_id, -1)
          )
"#
        )
    };
}
pub const ADVANCE_CHANNEL_MESSAGE_HEAD_SQL: &str = advance_channel_head!("");
// The projector advances exactly one contiguous PTS at a time. Include the
// legacy fields in the same UPDATE so retries never bump the count or version.
macro_rules! project_head {
    () => {
        advance_channel_head!(
    ", last_message_id = $3, last_message_at = $4, message_count = COALESCE(message_count, 0) + 1,
       updated_at = GREATEST(updated_at, $4)"
        )
    };
}
pub const PROJECT_CHANNEL_MESSAGE_HEAD_SQL: &str = project_head!();

/// The standalone writer can refresh an existing cache entry directly from
/// the guarded UPDATE. Raft followers only need the write.
#[derive(Debug, Clone, Copy, sqlx::FromRow, serde::Serialize, serde::Deserialize)]
pub struct CommittedHead {
    pub last_message_id: i64,
    pub last_message_at: i64,
    pub message_count: i64,
    pub updated_at: i64,
    pub sync_version: i64,
}

pub async fn commit_message_head(
    tx: &mut Transaction<'_, Postgres>,
    channel: i64,
    pts: i64,
    message: i64,
    created_at: i64,
) -> Result<Option<CommittedHead>, sqlx::Error> {
    sqlx::query_as(concat!(
        project_head!(),
        " RETURNING last_message_id,last_message_at,message_count,updated_at,sync_version",
    ))
    .bind(channel)
    .bind(pts)
    .bind(message)
    .bind(created_at)
    .fetch_optional(&mut **tx)
    .await
}

pub async fn record_retired(
    tx: &mut Transaction<'_, Postgres>,
    slot: i16,
    floors: (i64, i64, i64, i64, i64),
) -> Result<()> {
    let (channel, group, member, entity, device) = floors;
    let updated = sqlx::query(
        "UPDATE public.privchat_raft_retired SET
                channel_id=GREATEST(channel_id,$2),
                group_version=GREATEST(group_version,$3),
                member_version=GREATEST(member_version,$4),
                entity_version=GREATEST(entity_version,$5),
                device_id=GREATEST(device_id,$6)
             WHERE slot=$1",
    )
    .bind(slot)
    .bind(channel)
    .bind(group)
    .bind(member)
    .bind(entity)
    .bind(device)
    .execute(&mut **tx)
    .await?;
    ensure!(
        updated.rows_affected() == 1,
        "missing retired sequence floors"
    );
    Ok(())
}

// The less common attachment, revoke and group-rename paths use the
// original SQL validation in an uncommitted transaction. Freeze its rows
// before releasing locks, including recipients, file references and IDs.
pub async fn capture(
    tx: &mut Transaction<'_, Postgres>,
    id: i64,
    revoke: Option<(i64, i64, i64)>,
    rename: Option<(String, Option<String>, i64)>,
) -> Result<Event> {
    let (commit,message,registry,dedup,outbox,recipients,files):(Value,Option<Value>,Option<Value>,Option<Value>,Value,Vec<i64>,Value)=
            sqlx::query_as("SELECT to_jsonb(c),
            (SELECT to_jsonb(m) FROM privchat_messages m WHERE m.message_id=c.server_msg_id AND m.pts=c.pts),
            (SELECT to_jsonb(r) FROM privchat_client_msg_registry r WHERE r.server_msg_id=c.server_msg_id),
            (SELECT to_jsonb(d) FROM privchat_message_dedup d WHERE d.message_id=c.server_msg_id),
            to_jsonb(o), ARRAY(SELECT user_id FROM privchat_message_dispatch_recipient WHERE event_id=c.id ORDER BY user_id),
            COALESCE((SELECT jsonb_agg(to_jsonb(f)) FROM privchat_message_file_refs f WHERE f.message_id=c.server_msg_id),'[]')
            FROM privchat_commit_log c JOIN privchat_message_dispatch_outbox o ON o.event_id=c.id WHERE c.id=$1")
            .bind(id).fetch_one(&mut **tx).await?;
    Ok(Event {
        commit,
        message,
        registry,
        dedup,
        outbox,
        recipients,
        files: serde_json::from_value(files)?,
        revoke,
        rename,
    })
}
pub async fn persist(
    event: &Event,
    tx: &mut Transaction<'_, Postgres>,
    system_type: u32,
) -> Result<()> {
    let c = &event.commit;
    let ch = c["channel_id"]
        .as_i64()
        .context("invalid commit identity or PTS")?;
    let pts = c["pts"]
        .as_i64()
        .context("invalid commit identity or PTS")?;
    let id = c["id"].as_i64().context("invalid commit identity or PTS")?;
    let ts = c["created_at"].as_i64().context("missing commit time")?;
    let n=sqlx::query("INSERT INTO privchat_channel_pts(channel_id,current_pts,created_at,updated_at)
            SELECT $1::bigint,$2::bigint,$3::bigint,$3 WHERE $2=1 OR EXISTS(SELECT FROM privchat_channel_pts WHERE channel_id=$1)
            ON CONFLICT(channel_id) DO UPDATE SET current_pts=excluded.current_pts,updated_at=excluded.updated_at
            WHERE privchat_channel_pts.current_pts=excluded.current_pts-1")
           .bind(ch).bind(pts).bind(ts).execute(&mut **tx).await?;
    ensure!(n.rows_affected() == 1, "unexpected previous channel PTS");
    if let Some((name, description, at)) = &event.rename {
        let changed = sqlx::query(
            "UPDATE privchat_groups SET name=$2,description=$3,updated_at=$4 WHERE group_id=$1",
        )
        .bind(ch)
        .bind(name)
        .bind(description)
        .bind(at)
        .execute(&mut **tx)
        .await?;
        ensure!(changed.rows_affected() == 1, "missing group profile");
    }
    macro_rules! insert {
        ($table:literal,$value:expr) => {
            sqlx::query(concat!(
                "INSERT INTO ",
                $table,
                " SELECT * FROM jsonb_populate_record(NULL::",
                $table,
                ",$1)"
            ))
            .bind($value)
            .execute(&mut **tx)
            .await?
        };
    }
    if let Some(m) = &event.message {
        insert!("privchat_messages", m);
        if m["message_type"] != system_type {
            sqlx::query("INSERT INTO privchat_user_channels(user_id,channel_id,unread_count,is_pinned,is_muted,updated_at)
                    SELECT u,$2,1,false,false,$3 FROM unnest($1::bigint[]) u WHERE u<>$4 ORDER BY u
                    ON CONFLICT(user_id,channel_id) DO UPDATE SET unread_count=COALESCE(privchat_user_channels.unread_count,0)+1,
                    updated_at=excluded.updated_at")
                    .bind(&event.recipients).bind(ch).bind(ts).bind(m["sender_id"].as_i64().context("sender")?)
                    .execute(&mut **tx).await?;
        }
        let mid = m["message_id"].as_i64().context("missing message id")?;
        for f in &event.files {
            let changed = crate::file_upload::bind_message(
                tx,
                f["file_id"].as_i64().context("missing file")?,
                m["sender_id"].as_i64().context("sender")?,
                mid,
            ).await?;
            ensure!(changed, "attachment ownership changed");
            insert!("privchat_message_file_refs", f);
        }
        sqlx::query(PROJECT_CHANNEL_MESSAGE_HEAD_SQL)
            .bind(ch)
            .bind(pts)
            .bind(mid)
            .bind(m["created_at"].as_i64().context("missing message time")?)
            .execute(&mut **tx)
            .await?;
    }
    if event.outbox["event_kind"] == 3 {
        crate::message_commit::reaction::replay(tx, c).await?;
    }
    if let Some((target, at, by)) = event.revoke {
        let n=sqlx::query("UPDATE privchat_messages SET revoked=true,revoked_at=$1,revoked_by=$2,updated_at=$1 WHERE message_id=$3 AND channel_id=$4")
                .bind(at).bind(by).bind(target).bind(ch).execute(&mut **tx).await?;
        ensure!(n.rows_affected() == 1, "revoke target missing");
        discount_revoked(tx, target, ch, at, system_type as i16).await?;
    }
    insert!("privchat_commit_log", c);
    if let Some(r) = &event.registry {
        insert!("privchat_client_msg_registry", r);
    }
    if let Some(d) = &event.dedup {
        insert!("privchat_message_dedup", d);
    }
    insert!("privchat_message_dispatch_outbox", &event.outbox);
    sqlx::query("INSERT INTO privchat_message_dispatch_recipient(event_id,user_id,next_attempt_at) SELECT $1,u,$3 FROM unnest($2::bigint[]) u")
            .bind(id).bind(&event.recipients).bind(ts).execute(&mut **tx).await?;
    Ok(())
}

pub async fn mute(
    tx: &mut Transaction<'_, Postgres>,
    channel: i64,
    user: i64,
    until: Option<i64>,
    ts: i64,
) -> Result<()> {
    let n=sqlx::query("UPDATE privchat_group_members SET mute_until=$3,updated_at=$4 WHERE group_id=$1 AND user_id=$2 AND left_at IS NULL")
                    .bind(channel).bind(user).bind(until).bind(ts).execute(&mut **tx).await?;
    ensure!(n.rows_affected() == 1, "mute target changed");
    Ok(())
}
pub async fn delivered(tx: &mut Transaction<'_, Postgres>, r: &Receipt) -> Result<()> {
    // The source message must already be present in this partition's prefix.
    // Do not silently advance the projection on a missing or conflicting row.
    let inserted = sqlx::query(
        "INSERT INTO privchat_message_delivery_receipts
          (server_message_id,receipt_type,channel_id,sender_id,recipient_user_id,ack_session_id,delivered_at,created_at,notify_pts,notify_due)
         SELECT m.message_id,'delivered',m.channel_id,m.sender_id,$4,$5,$6,$6,m.pts,(extract(epoch from statement_timestamp())*1000)::bigint
         FROM privchat_messages m JOIN privchat_channels c ON m.channel_id=c.channel_id
         WHERE m.message_id=$1 AND m.channel_id=$2 AND m.sender_id=$3 AND c.channel_type=0
         AND ((c.direct_user1_id=$3 AND c.direct_user2_id=$4)
           OR (c.direct_user2_id=$3 AND c.direct_user1_id=$4))
         ON CONFLICT (server_message_id,receipt_type) DO NOTHING")
        .bind(r.server_message_id as i64).bind(r.channel_id as i64).bind(r.sender_id as i64)
        .bind(r.recipient_user_id as i64).bind(r.ack_session_id as i64).bind(r.delivered_at as i64)
        .execute(&mut **tx).await?.rows_affected();
    if inserted == 0 {
        let same: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM privchat_message_delivery_receipts
             WHERE server_message_id=$1 AND receipt_type='delivered'
             AND channel_id=$2 AND sender_id=$3 AND recipient_user_id=$4)",
        )
        .bind(r.server_message_id as i64)
        .bind(r.channel_id as i64)
        .bind(r.sender_id as i64)
        .bind(r.recipient_user_id as i64)
        .fetch_one(&mut **tx)
        .await?;
        ensure!(
            same,
            "delivery receipt missing source or conflicting participants"
        );
    }
    Ok(())
}

pub(crate) async fn discount_revoked(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>, target: i64, ch: i64, at: i64, system_type: i16,
) -> std::result::Result<(), sqlx::Error> {
    sqlx::query(concat!(
        "UPDATE privchat_user_channels uc SET unread_count=GREATEST(0,uc.unread_count-1),updated_at=$3",
        crate::read_cursor::audience_source!(),
        " WHERE m.message_id=$1 AND m.channel_id=$2 AND uc.channel_id=m.channel_id
          AND uc.user_id<>m.sender_id AND uc.unread_count>0 AND m.message_type<>$4
          AND COALESCE((SELECT last_read_pts FROM privchat_channel_read_cursor rc
              WHERE rc.user_id=uc.user_id AND rc.channel_id=uc.channel_id),0)<m.pts AND ",
        crate::read_cursor::eligible_recipient!("uc.user_id")
    ))
    .bind(target).bind(ch).bind(at).bind(system_type)
    .execute(&mut **tx).await?;
    Ok(())
}
