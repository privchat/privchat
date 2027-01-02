//! Database inputs for ordered sends. These reads run before replication.
pub mod admission;
use anyhow::Result;
use privchat_internal::timeline::MessageDeliveryReceiptRecord as Receipt;
use serde_json::Value;
use sqlx::{PgPool, Postgres, Transaction};

// Keep refusal checks and admission on the same policy predicate. Refusal
// attestation must not treat an inactive account as a group policy denial.
macro_rules! group_policy {
    () => {
        "SELECT g.status=0 AND COALESCE(m.mute_until,0)<=$3
            AND (m.role IN (0,1) OR (m.role=2 AND NOT g.all_muted AND g.allow_member_post))
            AND COALESCE(m.permissions->>'can_send_message','true')='true'
         FROM privchat_groups g JOIN privchat_group_members m ON m.group_id=g.group_id
         WHERE g.group_id=$1 AND m.user_id=$2 AND m.left_at IS NULL FOR SHARE OF g,m"
    };
}

// The actor row must be locked before consulting the policy. CASE skips the
// policy subquery for disabled users. All three locks survive until tx ends.
const GROUP_SEND: &str = concat!(
    "WITH actor AS MATERIALIZED (
       SELECT status=0 AS active FROM privchat_users WHERE user_id=$2 FOR SHARE
     ) SELECT active, CASE WHEN active THEN (
         SELECT COALESCE(allowed::int, -1) FROM (",
    group_policy!(),
    ") AS policy(allowed)) END FROM actor"
);

// Recheck after acquiring the ordering guards. The RPC may have passed
// authorization just before a policy change or member demotion.
pub async fn group_post_allowed(
    tx: &mut Transaction<'_, Postgres>,
    channel: i64,
    sender: i64,
    now: i64,
) -> Result<bool> {
    Ok(sqlx::query_scalar::<_, bool>(group_policy!())
        .bind(channel)
        .bind(sender)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?
        .unwrap_or(false))
}

/// Existing receipts only. Admission must retain the row lock until decision.
pub async fn receipt_session(
    pool: &PgPool,
    sender: i64,
    device: uuid::Uuid,
    version: i64,
) -> Result<bool> {
    let mut tx = pool.begin().await?;
    let active = session_active(&mut tx, sender, device, version).await?;
    tx.rollback().await?;
    Ok(active)
}

pub async fn session_active(
    tx: &mut Transaction<'_, Postgres>,
    sender: i64,
    device: uuid::Uuid,
    version: i64,
) -> Result<bool> {
    let active: Option<bool> = sqlx::query_scalar(
        "SELECT session_state=0 AND session_version=$3
            FROM privchat_devices WHERE user_id=$1 AND device_id=$2 FOR SHARE",
    )
    .bind(sender)
    .bind(device)
    .bind(version)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(active == Some(true))
}

/// Only attest a denial while the membership and policy rows are locked together.
pub async fn confirmed_refusal(pool: &PgPool, channel: i64, sender: i64) -> Result<i64> {
    anyhow::ensure!(channel > 0 && sender > 0, "invalid refusal subject");
    let mut tx = pool.begin().await?;
    let membership_version = refusal_version(&mut tx, channel, sender).await?;
    anyhow::ensure!(
        !group_post_allowed(
            &mut tx,
            channel,
            sender,
            chrono::Utc::now().timestamp_millis()
        )
        .await?,
        "stale group refusal"
    );
    tx.rollback().await?;
    anyhow::ensure!(membership_version >= 0, "invalid membership version");
    Ok(membership_version)
}

pub async fn refusal_version(
    tx: &mut Transaction<'_, Postgres>,
    channel: i64,
    sender: i64,
) -> Result<i64> {
    let membership_version = sqlx::query_scalar::<_, i64>(
        "SELECT c.membership_version FROM privchat_channels c JOIN privchat_group_members m
         ON m.group_id=c.channel_id WHERE c.channel_id=$1 AND c.channel_type=1
         AND m.user_id=$2 AND m.left_at IS NULL FOR SHARE OF c,m",
    )
    .bind(channel)
    .bind(sender)
    .fetch_one(&mut **tx)
    .await?;
    Ok(membership_version)
}

pub struct ProposalSession {
    pub sender: i64,
    pub device: uuid::Uuid,
    pub version: i64,
}

// Lock the device before the channel. A rejected session emits no outer
// row. An authorized session with a missing channel emits one NULL row.
// The lateral dependency prevents locking a channel on a stale session.
macro_rules! fenced_channel {
    ($lock:literal) => {
        concat!(
            "WITH actor AS MATERIALIZED (
               SELECT user_id FROM privchat_devices
               WHERE user_id=$2 AND device_id=$3 AND session_state=0 AND session_version=$4
               FOR SHARE
             )
             SELECT c.channel_type,c.membership_version,c.direct_user1_id,c.direct_user2_id
             FROM actor LEFT JOIN LATERAL (
                SELECT channel_type,membership_version,direct_user1_id,direct_user2_id
                FROM privchat_channels WHERE channel_id=$1 AND actor.user_id=$2 ",
            $lock,
            ") c ON true"
        )
    };
}

/// None means a rejected device session. Database and channel errors fail
/// separately so they cannot be mistaken for a revoked credential.
pub async fn lock_recipients(
    tx: &mut Transaction<'_, Postgres>,
    ch: i64,
    expected_type: Option<i16>,
    pending_head: bool,
    session: Option<ProposalSession>,
) -> Result<Option<(i16, i64, Vec<i64>)>> {
    lock_recipients_in(tx, ch, expected_type, pending_head, session).await
}

async fn lock_recipients_in(
    tx: &mut sqlx::PgConnection,
    ch: i64,
    expected_type: Option<i16>,
    pending_head: bool,
    session: Option<ProposalSession>,
) -> Result<Option<(i16, i64, Vec<i64>)>> {
    // The projection may already be updating non-key channel head columns.
    // ORDER excludes policy changes and the channel guard serializes sends.
    let (ty, version, a, b): (i16, i64, Option<i64>, Option<i64>) = if let Some(session) = session {
        let sql = if pending_head {
            fenced_channel!("FOR KEY SHARE")
        } else {
            fenced_channel!("FOR UPDATE")
        };
        let row = sqlx::query_as::<_, (Option<i16>, Option<i64>, Option<i64>, Option<i64>)>(sql)
            .bind(ch)
            .bind(session.sender)
            .bind(session.device)
            .bind(session.version)
            .fetch_optional(&mut *tx)
            .await?;
        match row {
            None => return Ok(None),
            Some((Some(ty), Some(version), a, b)) => (ty, version, a, b),
            _ => anyhow::bail!("missing proposal channel"),
        }
    } else {
        let sql = if pending_head {
            "SELECT channel_type,membership_version,direct_user1_id,direct_user2_id FROM privchat_channels WHERE channel_id=$1 FOR KEY SHARE"
        } else {
            "SELECT channel_type,membership_version,direct_user1_id,direct_user2_id FROM privchat_channels WHERE channel_id=$1 FOR UPDATE"
        };
        sqlx::query_as(sql).bind(ch).fetch_one(&mut *tx).await?
    };
    // Use a fresh statement snapshot after acquiring the channel lock.
    if expected_type != Some(ty) {
        anyhow::bail!("channel type mismatch");
    }
    let mut recipients:Vec<i64>=match ty {
            0=>[a,b].into_iter().flatten().collect(),
            1=>sqlx::query_scalar("SELECT user_id FROM privchat_group_members WHERE group_id=$1 AND left_at IS NULL ORDER BY user_id FOR SHARE")
                .bind(ch).fetch_all(&mut *tx).await?,
            _=>sqlx::query_scalar("SELECT user_id FROM privchat_channel_participants WHERE channel_id=$1 AND left_at IS NULL ORDER BY user_id FOR SHARE")
                .bind(ch).fetch_all(&mut *tx).await?,
        };
    recipients.dedup();
    Ok(Some((ty, version, recipients)))
}

pub async fn next_position(tx: &mut Transaction<'_, Postgres>, ch: i64) -> Result<(i64, i64)> {
    let (base,id):(i64,i64)=sqlx::query_as("SELECT COALESCE((SELECT current_pts FROM privchat_channel_pts WHERE channel_id=$1),0)+1,nextval('privchat_commit_log_id_seq')")
            .bind(ch).fetch_one(&mut **tx).await?;
    Ok((base, id))
}

/// Read the projected base and allocate an event ID only for the channel
/// generation locked by Msg. This read must not wait on Msg's row lock.
/// Unused sequence values are harmless. Only Raft consumes a timeline PTS.
pub async fn plan_position(
    db: &PgPool,
    channel: i64,
    version: i64,
) -> Result<(i64, i64)> {
    Ok(sqlx::query_as(
        "SELECT COALESCE(p.current_pts,0)+1,nextval('public.privchat_commit_log_id_seq')
         FROM public.privchat_channels c LEFT JOIN public.privchat_channel_pts p USING(channel_id)
         WHERE c.channel_id=$1 AND c.membership_version=$2",
    )
    .bind(channel)
    .bind(version)
    .fetch_one(db)
    .await?)
}

pub async fn send_allowed(
    tx: &mut Transaction<'_, Postgres>,
    channel: i64,
    sender: i64,
    ty: i16,
    recipients: &[i64],
) -> Result<bool> {
    send_allowed_in(tx, channel, sender, ty, recipients).await
}

async fn send_allowed_in(
    tx: &mut sqlx::PgConnection,
    channel: i64,
    sender: i64,
    ty: i16,
    recipients: &[i64],
) -> Result<bool> {
    if !recipients.contains(&sender) {
        return Ok(false);
    }
    if ty == 0 {
        let peer = recipients
            .iter()
            .copied()
            .find(|id| *id != sender)
            .unwrap_or(sender);
        return direct_allowed(tx, channel, sender, peer).await;
    }
    if ty != 1 {
        return active_sender_in(tx, sender).await;
    }
    let decision = sqlx::query_as::<_, (bool, Option<i32>)>(GROUP_SEND)
        .bind(channel)
        .bind(sender)
        .bind(chrono::Utc::now().timestamp_millis())
        .fetch_optional(&mut *tx)
        .await?;
    // No membership row is a denial. A NULL policy on an existing row
    // is a data error and must never produce a replicated SendDenied.
    match decision {
        Some((true, Some(1))) => Ok(true),
        Some((_, Some(-1))) => anyhow::bail!("invalid null group send policy"),
        _ => Ok(false),
    }
}

async fn direct_allowed(
    tx: &mut sqlx::PgConnection,
    channel: i64,
    sender: i64,
    peer: i64,
) -> Result<bool> {
    let (owner_pair,assistant,blocked,friends,removed,privacy):
        (bool,bool,bool,bool,bool,Value)=sqlx::query_as(
        "SELECT COALESCE(c.create_source=$4 AND c.create_source_id=
              (CASE WHEN s.user_type=0 AND p.user_type=3 THEN s.user_id
                    WHEN p.user_type=0 AND s.user_type=3 THEN p.user_id END)::text,false),
           3 IN (s.user_type,p.user_type),
           EXISTS(SELECT FROM privchat_blacklist WHERE (user_id,blocked_user_id) IN (($1,$2),($2,$1))),
           EXISTS(SELECT FROM privchat_friendships WHERE (user_id,friend_id) IN (($1,$2),($2,$1)) AND status=1),
           EXISTS(SELECT FROM privchat_friendships WHERE (user_id,friend_id) IN (($1,$2),($2,$1)) AND status=2),
           COALESCE(p.privacy_settings,'{}'::jsonb)
         FROM privchat_channels c
         JOIN privchat_users s ON s.user_id=$1 AND s.status=0
         JOIN privchat_users p ON p.user_id=$2 AND p.status=0
         WHERE c.channel_id=$3 AND c.channel_type=0
           AND (c.direct_user1_id,c.direct_user2_id) IN (($1,$2),($2,$1))
         FOR SHARE OF s,p")
        .bind(sender).bind(peer).bind(channel).bind(crate::relationship::SOURCE)
        .fetch_optional(&mut *tx).await?.unwrap_or_default();
    if blocked || privacy.is_null() {
        return Ok(false);
    }
    if assistant {
        return Ok(owner_pair);
    }
    if friends || peer == sender {
        return Ok(true);
    }
    Ok(!removed
        && crate::privacy::UserPrivacySettings::from_stored(peer as u64, Some(privacy))?
            .allow_receive_message_from_non_friend)
}

pub async fn active_sender(tx: &mut Transaction<'_, Postgres>, sender: i64) -> Result<bool> {
    active_sender_in(tx, sender).await
}

async fn active_sender_in(tx: &mut sqlx::PgConnection, sender: i64) -> Result<bool> {
    let active: Option<bool> =
        sqlx::query_scalar("SELECT status=0 FROM privchat_users WHERE user_id=$1 FOR SHARE")
            .bind(sender)
            .fetch_optional(&mut *tx)
            .await?;
    Ok(active == Some(true))
}

pub async fn plan_delivery(
    pool: &PgPool,
    message: u64,
    peer: u64,
    session: u64,
    at: u64,
) -> Result<Option<Receipt>> {
    let row: Option<(i64, i64)> = sqlx::query_as(
        "SELECT m.channel_id,m.sender_id FROM privchat_messages m
         JOIN privchat_channels c ON c.channel_id=m.channel_id
         WHERE m.message_id=$1 AND c.channel_type=0
         AND ((c.direct_user1_id=m.sender_id AND c.direct_user2_id=$2)
           OR (c.direct_user2_id=m.sender_id AND c.direct_user1_id=$2))
         AND m.sender_id<>$2 AND NOT EXISTS (
            SELECT 1 FROM privchat_message_delivery_receipts
            WHERE server_message_id=$1 AND receipt_type='delivered')",
    )
    .bind(i64::try_from(message)?)
    .bind(i64::try_from(peer)?)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(channel, sender)| Receipt {
        channel_id: channel as u64,
        sender_id: sender as u64,
        server_message_id: message,
        recipient_user_id: peer,
        ack_session_id: session,
        delivered_at: at,
    }))
}

pub async fn delivery_won(pool: &PgPool, r: &Receipt) -> Result<bool> {
    let won: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM privchat_message_delivery_receipts
         WHERE server_message_id=$1 AND receipt_type='delivered' AND ack_session_id=$2
         AND delivered_at=$3 AND recipient_user_id=$4 AND sender_id=$5 AND channel_id=$6)",
    )
    .bind(r.server_message_id as i64)
    .bind(r.ack_session_id as i64)
    .bind(r.delivered_at as i64)
    .bind(r.recipient_user_id as i64)
    .bind(r.sender_id as i64)
    .bind(r.channel_id as i64)
    .fetch_one(pool)
    .await?;
    Ok(won)
}
